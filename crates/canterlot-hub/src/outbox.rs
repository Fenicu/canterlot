use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use canterlot_proto::{
    limits::{MAX_MESSAGE_BYTES, check_deliver_input},
    worker::v1::{
        CancelInput, Command, CompactSession, ContentBlock, ControlDown, DeliverDecision,
        DeliverInput, ForkRecipe, GoInput, GoStart, GoSteer, Instructions, Interrupt,
        RemoveWorktree, ResolveOwnerLost, SettingsOverride, StartExecution, SteerInput,
        StopExecution, WithdrawInput, WorktreeSpec, command, control_down,
    },
};
use prost::Message;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row, postgres::PgListener};
use tokio::{
    sync::{broadcast, mpsc, watch},
    time::Instant,
};
use uuid::Uuid;

use crate::{
    config::HubTimers,
    delivery::{
        receipts::{ApplyOutcome, InputReceipt, apply_input_receipt_in_tx},
        submit,
    },
    dispatcher::wait_for_shutdown,
    session::{AppProbeReply, Availability, Registry},
};

#[derive(sqlx::FromRow)]
pub struct CommandRow {
    pub id: Uuid,
    pub machine_id: Uuid,
    pub conversation_id: Option<Uuid>,
    pub execution_id: Option<Uuid>,
    pub execution_generation: Option<i64>,
    pub kind: String,
    pub payload: Value,
    pub dispatch_attempt: i32,
}

#[derive(Debug, thiserror::Error)]
pub enum OutboxError {
    #[error("invalid_command")]
    InvalidCommand,
    #[error("resource_limit")]
    ResourceLimit,
    #[error("capability_missing")]
    CapabilityMissing,
    #[error("session_changed")]
    SessionChanged,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InputPayload {
    input_id: Uuid,
    conversation_id: Uuid,
    content: Vec<submit::ContentBlock>,
    /// Те же вложения, что и блоки `attachment` в `content`; поле служит для проверок в SQL.
    #[serde(default)]
    #[allow(dead_code)]
    attachment_ids: Vec<Uuid>,
    settings: Option<SettingsPayload>,
    settings_rev: Option<i64>,
    /// Сводка о родителе для бокового чата; пусто у обычной сессии.
    #[serde(default)]
    side_preface: String,
    /// История после отката для свежей родной сессии и сам откат: по нему квитанция
    /// отмечает, что история принята.
    #[serde(default)]
    rewind_preface: String,
    #[serde(default)]
    #[allow(dead_code)]
    rewind_id: Option<Uuid>,
    /// Часть истории внутри приставки: по принятой выдаче она и становится «что видел агент».
    #[serde(default)]
    #[allow(dead_code)]
    rewind_excerpt: String,
    /// Ветки делегатов для пробы слияния на конец хода (`git_merge_probe_v1`).
    #[serde(default)]
    merge_branches: Vec<String>,
    /// Прямой ввод владельца для Codex multiple-choice (`codex_multiple_choice_v1`).
    #[serde(default)]
    #[allow(dead_code)]
    direct_owner_input: bool,
    /// Неизменяемая привязка именованной команды Go; для обычных команд отсутствует.
    #[serde(default)]
    #[allow(dead_code)]
    go_binding: Option<Value>,
}
#[derive(Deserialize)]
struct SettingsPayload {
    model: Option<String>,
    effort: Option<String>,
    permission_mode: Option<String>,
    /// Снимок инструкций пресета (задача 3 кладёт сюда объект `instructions`).
    #[serde(default)]
    instructions: Option<InstructionPayload>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstructionPayload {
    mode: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    preset_id: String,
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    title: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorktreePayload {
    source_workdir: String,
    branch: String,
    base: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SteerPayload {
    input_id: Uuid,
    conversation_id: Uuid,
    content: Vec<submit::ContentBlock>,
    #[serde(default)]
    #[allow(dead_code)]
    attachment_ids: Vec<Uuid>,
    settings: Option<SettingsPayload>,
    #[allow(dead_code)]
    settings_rev: Option<i64>,
    #[serde(default)]
    expected_running_command_id: String,
    /// Заметки в тексте вливания: нужны только квитанции на хабе.
    #[serde(default)]
    #[allow(dead_code)]
    note_ids: Vec<Uuid>,
    /// Неизменяемая привязка именованного вливания Go.
    #[serde(default)]
    #[allow(dead_code)]
    go_binding: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemoveWorktreePayload {
    source_workdir: String,
    path: String,
    branch: String,
    #[serde(default)]
    force: bool,
}

fn instructions_proto(payload: &Option<InstructionPayload>) -> Option<Instructions> {
    payload.as_ref().map(|preset| Instructions {
        mode: preset.mode.clone(),
        text: preset.text.clone(),
        preset_id: preset.preset_id.clone(),
        revision: preset.revision,
        title: preset.title.clone(),
    })
}

fn text(payload: &Value, key: &str) -> Result<String, OutboxError> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(OutboxError::InvalidCommand)
}

/// Попытка задачи в команде несущей. Строка, записанная до повторов, поля не несёт: 0, что
/// воркер читает как первую попытку.
fn carrier_attempt(payload: &Value) -> u32 {
    payload
        .get("attempt")
        .and_then(Value::as_u64)
        .and_then(|attempt| u32::try_from(attempt).ok())
        .unwrap_or(0)
}

fn target(payload: &Value) -> Result<(String, u32), OutboxError> {
    let id = text(payload, "target_command_id")?;
    Uuid::parse_str(&id).map_err(|_| OutboxError::InvalidCommand)?;
    let attempt = payload
        .get("target_dispatch_attempt")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or(OutboxError::InvalidCommand)?;
    Ok((id, attempt))
}

pub fn to_proto_for_session(row: &CommandRow, registry: &Registry) -> Result<Command, OutboxError> {
    to_proto_with_capability(row, &registry.capabilities(row.machine_id))
}

fn to_proto_for_connection(
    row: &CommandRow,
    registry: &Registry,
    connection: Uuid,
) -> Result<Command, OutboxError> {
    let capabilities = registry
        .capabilities_for_connection(row.machine_id, connection)
        .ok_or(OutboxError::SessionChanged)?;
    to_proto_with_capability(row, &capabilities)
}

fn to_proto_with_capability(
    row: &CommandRow,
    capabilities: &[String],
) -> Result<Command, OutboxError> {
    let has = |wanted: &str| capabilities.iter().any(|capability| capability == wanted);
    let pilot = has(crate::session::CAPABILITY_PILOT_V1);
    // Именованные команды Go не превращаются в обычные и не идут старому воркеру.
    if crate::go_named::is_named_command_kind(&row.kind)
        && !has(crate::session::CAPABILITY_GO_EXECUTION_V1)
    {
        return Err(OutboxError::CapabilityMissing);
    }
    // Старый воркер проигнорировал бы снимок и запустил конфигурацию владельца.
    if row.kind == "start_execution"
        && row
            .payload
            .pointer("/instructions/mode")
            .and_then(Value::as_str)
            .is_some_and(|mode| mode != "owner")
        && !has(crate::session::CAPABILITY_INSTRUCTIONS_V1)
    {
        return Err(OutboxError::CapabilityMissing);
    }
    if row.kind == "compact_session" && !has(crate::session::CAPABILITY_COMPACT_V1) {
        return Err(OutboxError::CapabilityMissing);
    }
    // Старый воркер запустил бы сессию в исходном каталоге вместо рабочей копии.
    if ((row.kind == "start_execution" && row.payload.get("worktree").is_some())
        || row.kind == "remove_worktree")
        && !has(crate::session::CAPABILITY_SESSION_TOOLS_V1)
    {
        return Err(OutboxError::CapabilityMissing);
    }
    // Старый воркер не знает флага и загрузил бы MCP-серверы владельца в делегированную сессию.
    if row.kind == "start_execution"
        && isolate_mcp(&row.payload)
        && !has(crate::session::CAPABILITY_SESSION_TOOLS_V1)
    {
        return Err(OutboxError::CapabilityMissing);
    }
    // Воркер без `mcp_servers_v1` взял бы список из worker.toml и дал делегату не тот набор.
    if row.kind == "start_execution"
        && row.payload.get("delegate_mcp_servers").is_some()
        && !has(crate::session::CAPABILITY_MCP_SERVERS_V1)
    {
        return Err(OutboxError::CapabilityMissing);
    }
    // Воркер без `remote_spawn_v1` не сверил бы каталоги с каноническими: хаб проверил их по тексту.
    if row.kind == "start_execution"
        && remote_flag(&row.payload)
        && !has(crate::session::CAPABILITY_REMOTE_SPAWN_V1)
    {
        return Err(OutboxError::CapabilityMissing);
    }
    // Форк от родителя понимает только воркер с боковым чатом; иначе копия
    // запустилась бы обычной сессией и получила бы запись в родительскую.
    if row.kind == "start_execution"
        && (row.payload.get("canterlot_mcp").and_then(Value::as_str) == Some("side")
            || row
                .payload
                .get("fork_from_native")
                .and_then(Value::as_str)
                .is_some_and(|native| !native.is_empty()))
        && !has(crate::session::CAPABILITY_SIDE_CHAT_V1)
    {
        return Err(OutboxError::CapabilityMissing);
    }
    // Нативный форк ветки понимает только соединение, объявившее его для этого харнесса.
    // Обычный путь перепроверки (захват outbox) к этому моменту уже переводит ветку в текст,
    // поэтому здесь остаётся защита от вызова в обход.
    if row.kind == "start_execution"
        && let Some(harness) = row
            .payload
            .pointer("/fork_recipe/harness")
            .and_then(Value::as_str)
        && !crate::session::supports_fork_at(capabilities, harness)
    {
        return Err(OutboxError::CapabilityMissing);
    }
    if row.kind == "revoke_secret" && !has(crate::session::CAPABILITY_SECRET_REQUESTS_V2) {
        return Err(OutboxError::CapabilityMissing);
    }
    // Старый воркер отклонил бы неизвестный вид команды, а записи тредов остались бы: такую
    // команду не выпускаем из хаба.
    if row.kind == "forget_conversation" && !has(crate::session::CAPABILITY_FORGET_CONVERSATION_V1)
    {
        return Err(OutboxError::CapabilityMissing);
    }
    // Команды задач на месте уходят и переигрываются только на соединении с возможностью.
    if matches!(
        row.kind.as_str(),
        "start_inplace_job" | "cancel_inplace_job"
    ) && !has(crate::session::CAPABILITY_JOBS_INPLACE_V1)
    {
        return Err(OutboxError::CapabilityMissing);
    }
    // Команды несущей: только на соединении с `runners_v1`.
    if matches!(
        row.kind.as_str(),
        "stage_source"
            | "collect_outputs"
            | "cleanup_source"
            | "owner_job_finished"
            | "attach_runner"
    ) && !has(crate::session::CAPABILITY_RUNNERS_V1)
    {
        return Err(OutboxError::CapabilityMissing);
    }
    if row.kind == "resolve_owner_lost" && !has(crate::session::CAPABILITY_OWNER_EXIT_V1) {
        return Err(OutboxError::CapabilityMissing);
    }
    // Старый воркер отклонил бы неизвестный вид команды чисто, но ввод при этом
    // остался бы выданным без исполнителя: не выпускаем команду из хаба.
    if row.kind == "steer_input" && !has(crate::session::CAPABILITY_SEND_NOW_V1) {
        return Err(OutboxError::CapabilityMissing);
    }
    // Старый воркер проигнорировал бы поля ожидаемого хода и прервал бы любой: охранный
    // interrupt без возможности не выпускаем.
    if row.kind == "interrupt"
        && row.payload.get("expected_turn_id").is_some()
        && !has(crate::session::CAPABILITY_GUARDED_INTERRUPT_V1)
    {
        return Err(OutboxError::CapabilityMissing);
    }
    if row.kind == "goal_command" && !has(crate::session::CAPABILITY_GOALS_V1) {
        return Err(OutboxError::CapabilityMissing);
    }
    if row.kind == "deliver_input"
        && !pilot
        && (row.payload.get("settings").is_some()
            || row
                .payload
                .get("attachment_ids")
                .and_then(Value::as_array)
                .is_some_and(|ids| !ids.is_empty()))
    {
        return Err(OutboxError::CapabilityMissing);
    }
    let mut command = to_proto(row)?;
    let start = match &mut command.kind {
        Some(command::Kind::StartExecution(start)) => Some(start),
        Some(command::Kind::GoStart(go)) => go.start.as_mut(),
        _ => None,
    };
    if let Some(start) = start {
        start.capabilities = [
            crate::session::CAPABILITY_PILOT_V1,
            crate::session::CAPABILITY_TODO_V1,
            crate::session::CAPABILITY_COMPACT_V1,
            crate::session::CAPABILITY_BACKGROUND_V1,
            crate::session::CAPABILITY_SESSION_TOOLS_V1,
            crate::session::CAPABILITY_SEND_NOW_V1,
            crate::session::CAPABILITY_PROMPT_SUGGESTIONS_V1,
            crate::session::CAPABILITY_INLINE_NEXT_V1,
            crate::session::CAPABILITY_CODEX_MULTIPLE_CHOICE_V1,
        ]
        .into_iter()
        .filter(|capability| has(capability))
        .map(str::to_owned)
        .collect();
        // Старый воркер не знает записи PromptSuggested: флаг уходит только вместе с возможностью.
        start.prompt_suggestions &= has(crate::session::CAPABILITY_PROMPT_SUGGESTIONS_V1);
        // Ревизия подсказки в основном ответе — только на соединении, которое её понимает.
        start.inline_suggestion_revision = if has(crate::session::CAPABILITY_INLINE_NEXT_V1) {
            row.payload
                .get("inline_suggestion_revision")
                .and_then(Value::as_u64)
                .unwrap_or(0)
        } else {
            0
        };
        // Флаг корня Codex multiple-choice — только на соединении с этой возможностью.
        start.multiple_choice_root = has(crate::session::CAPABILITY_CODEX_MULTIPLE_CHOICE_V1)
            && row
                .payload
                .get("multiple_choice_root")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        // Старый воркер поле не знает и пропустил бы его: флаг уходит только вместе с возможностью.
        start.disable_claude_auto_memory &= has(crate::memory::CAPABILITY_MEMORY_SCOPE_V1);
        // Точки разреза и исход `fork_failed` — только на соединении, объявившем
        // нативный форк для харнесса этого запуска.
        start.fork_at = crate::session::supports_fork_at(capabilities, &start.harness);
    }
    if let Some(command::Kind::DeliverInput(input)) = &mut command.kind {
        input.direct_owner_input = has(crate::session::CAPABILITY_CODEX_MULTIPLE_CHOICE_V1)
            && row
                .payload
                .get("direct_owner_input")
                .and_then(Value::as_bool)
                .unwrap_or(false);
    }
    if command.encoded_len() > MAX_MESSAGE_BYTES {
        return Err(OutboxError::ResourceLimit);
    }
    Ok(command)
}

fn job_attempt(payload: &Value) -> Result<u32, OutboxError> {
    payload
        .get("attempt")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or(OutboxError::InvalidCommand)
}

fn remote_flag(payload: &Value) -> bool {
    payload
        .get("remote")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn isolate_mcp(payload: &Value) -> bool {
    payload
        .get("isolate_mcp")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub fn to_proto(row: &CommandRow) -> Result<Command, OutboxError> {
    let command = to_proto_unbounded(row)?;
    check_deliver_input(&command).map_err(|_| OutboxError::ResourceLimit)?;
    if envelope_bytes(&command) > MAX_MESSAGE_BYTES {
        return Err(OutboxError::ResourceLimit);
    }
    Ok(command)
}

/// Размер сообщения канала управления с этой командой.
pub(crate) fn envelope_bytes(command: &Command) -> usize {
    envelope(command.clone()).encoded_len()
}

/// Команда без проверки пределов: диспетчер подгоняет под них приставку отката.
pub(crate) fn to_proto_unbounded(row: &CommandRow) -> Result<Command, OutboxError> {
    let named_binding =
        || -> Result<canterlot_proto::worker::v1::GoExecutionBinding, OutboxError> {
            row.payload
                .get("go_binding")
                .and_then(crate::go_named::proto_binding_from_value)
                .ok_or(OutboxError::InvalidCommand)
        };
    let clone_row_with_kind = |kind: &str| CommandRow {
        id: row.id,
        machine_id: row.machine_id,
        conversation_id: row.conversation_id,
        execution_id: row.execution_id,
        execution_generation: row.execution_generation,
        kind: kind.to_owned(),
        payload: row.payload.clone(),
        dispatch_attempt: row.dispatch_attempt,
    };
    let kind = match row.kind.as_str() {
        "go_start" => {
            let binding = named_binding()?;
            let inner = to_proto_unbounded(&clone_row_with_kind("start_execution"))?;
            let Some(command::Kind::StartExecution(start)) = inner.kind else {
                return Err(OutboxError::InvalidCommand);
            };
            command::Kind::GoStart(GoStart {
                binding: Some(binding),
                start: Some(start),
            })
        }
        "go_input" => {
            let binding = named_binding()?;
            let inner = to_proto_unbounded(&clone_row_with_kind("deliver_input"))?;
            let Some(command::Kind::DeliverInput(input)) = inner.kind else {
                return Err(OutboxError::InvalidCommand);
            };
            command::Kind::GoInput(GoInput {
                binding: Some(binding),
                input: Some(input),
            })
        }
        "go_steer" => {
            let binding = named_binding()?;
            let inner = to_proto_unbounded(&clone_row_with_kind("steer_input"))?;
            let Some(command::Kind::SteerInput(steer)) = inner.kind else {
                return Err(OutboxError::InvalidCommand);
            };
            command::Kind::GoSteer(GoSteer {
                binding: Some(binding),
                steer: Some(steer),
            })
        }
        "deliver_input" => {
            let payload: InputPayload = serde_json::from_value(row.payload.clone())
                .map_err(|_| OutboxError::InvalidCommand)?;
            let _revision = payload.settings_rev;
            let mut content: Vec<ContentBlock> = payload
                .content
                .iter()
                .map(submit::ContentBlock::to_proto)
                .collect();
            // Сводка о сессии идёт перед вопросом владельца и хранится в самой команде:
            // повторная отправка несёт тот же текст.
            for preface in [&payload.side_preface, &payload.rewind_preface] {
                if !preface.is_empty() {
                    content.insert(
                        0,
                        submit::ContentBlock::Text {
                            text: preface.clone(),
                        }
                        .to_proto(),
                    );
                }
            }
            command::Kind::DeliverInput(DeliverInput {
                input_id: payload.input_id.to_string(),
                conversation_id: payload.conversation_id.to_string(),
                content,
                settings: payload.settings.map(|s| SettingsOverride {
                    model: s.model.unwrap_or_default(),
                    effort: s.effort.unwrap_or_default(),
                    permission_mode: s.permission_mode.unwrap_or_default(),
                    instructions: instructions_proto(&s.instructions),
                }),
                merge_branches: payload.merge_branches,
                direct_owner_input: false,
            })
        }
        "start_execution" => command::Kind::StartExecution(StartExecution {
            conversation_id: row
                .conversation_id
                .ok_or(OutboxError::InvalidCommand)?
                .to_string(),
            harness: text(&row.payload, "harness")?,
            workdir: text(&row.payload, "workdir")?,
            native_conversation_id: row
                .payload
                .get("native_conversation_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            model: row
                .payload
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            effort: row
                .payload
                .get("effort")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            permission_mode: row
                .payload
                .get("permission_mode")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            instructions: row
                .payload
                .get("instructions")
                .map(|value| {
                    serde_json::from_value::<InstructionPayload>(value.clone())
                        .map(|preset| Instructions {
                            mode: preset.mode,
                            text: preset.text,
                            preset_id: preset.preset_id,
                            revision: preset.revision,
                            title: preset.title,
                        })
                        .map_err(|_| OutboxError::InvalidCommand)
                })
                .transpose()?,
            capabilities: vec![],
            isolate_mcp: isolate_mcp(&row.payload),
            remote: remote_flag(&row.payload),
            fork_from_native: row
                .payload
                .get("fork_from_native")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            canterlot_mcp: row
                .payload
                .get("canterlot_mcp")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            delegate_mcp: row
                .payload
                .get("delegate_mcp_servers")
                .and_then(Value::as_array)
                .map(|names| canterlot_proto::worker::v1::McpDelegation {
                    names: names
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                }),
            prompt_suggestions: row
                .payload
                .get("prompt_suggestions")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            disable_claude_auto_memory: row
                .payload
                .get("disable_claude_auto_memory")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            worktree: row
                .payload
                .get("worktree")
                .map(|value| {
                    serde_json::from_value::<WorktreePayload>(value.clone())
                        .map(|spec| WorktreeSpec {
                            source_workdir: spec.source_workdir,
                            branch: spec.branch,
                            base: spec.base,
                        })
                        .map_err(|_| OutboxError::InvalidCommand)
                })
                .transpose()?,
            fork_recipe: row
                .payload
                .get("fork_recipe")
                .and_then(crate::executions::ForkRecipe::from_json)
                .map(|recipe| ForkRecipe {
                    harness: recipe.harness,
                    native_session_id: recipe.native_session_id,
                    cut: recipe.cut,
                }),
            // Флаги ставит только сборка команды для соединения: здесь способности нет,
            // поэтому поля выключены и не попадают в байты.
            fork_at: false,
            inline_suggestion_revision: 0,
            multiple_choice_root: false,
        }),
        "cancel_input" => {
            let (target_command_id, target_dispatch_attempt) = target(&row.payload)?;
            command::Kind::CancelInput(CancelInput {
                target_command_id,
                target_dispatch_attempt,
            })
        }
        "withdraw_input" => {
            let (target_command_id, target_dispatch_attempt) = target(&row.payload)?;
            command::Kind::WithdrawInput(WithdrawInput {
                target_command_id,
                target_dispatch_attempt,
            })
        }
        "deliver_decision" => {
            // Сопровождение ищет запрос по нативному идентификатору из своего SJ.
            let request_id = match row.payload.get("native_request_id") {
                Some(value) => value
                    .as_str()
                    .ok_or(OutboxError::InvalidCommand)?
                    .to_owned(),
                None => text(&row.payload, "request_id")?,
            };
            let decision_id = text(&row.payload, "decision_id")?;
            Uuid::parse_str(&decision_id).map_err(|_| OutboxError::InvalidCommand)?;
            let decision = row
                .payload
                .get("decision_payload")
                .filter(|value| value.is_object())
                .ok_or(OutboxError::InvalidCommand)?;
            command::Kind::DeliverDecision(DeliverDecision {
                request_id,
                decision_id,
                generation: row
                    .payload
                    .get("generation")
                    .and_then(Value::as_u64)
                    .ok_or(OutboxError::InvalidCommand)?,
                kind: text(&row.payload, "kind")?,
                decision_payload_json: serde_json::to_vec(decision)
                    .map_err(|_| OutboxError::InvalidCommand)?,
            })
        }
        "interrupt" => command::Kind::Interrupt(Interrupt {
            expected_turn_id: row
                .payload
                .get("expected_turn_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            progress_checkpoint: row
                .payload
                .get("progress_checkpoint")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
        }),
        "steer_input" => {
            let steer: SteerPayload = serde_json::from_value(row.payload.clone())
                .map_err(|_| OutboxError::InvalidCommand)?;
            command::Kind::SteerInput(SteerInput {
                input_id: steer.input_id.to_string(),
                conversation_id: steer.conversation_id.to_string(),
                content: steer
                    .content
                    .iter()
                    .map(submit::ContentBlock::to_proto)
                    .collect(),
                settings: steer.settings.map(|s| SettingsOverride {
                    model: s.model.unwrap_or_default(),
                    effort: s.effort.unwrap_or_default(),
                    permission_mode: s.permission_mode.unwrap_or_default(),
                    instructions: instructions_proto(&s.instructions),
                }),
                expected_running_command_id: steer.expected_running_command_id,
            })
        }
        "compact_session" => command::Kind::CompactSession(CompactSession {}),
        "goal_command" => command::Kind::GoalCommand(canterlot_proto::worker::v1::GoalCommand {
            action: text(&row.payload, "action")?,
            objective: row
                .payload
                .get("objective")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            token_budget: row.payload.get("token_budget").and_then(Value::as_i64),
        }),
        "remove_worktree" => {
            let remove: RemoveWorktreePayload = serde_json::from_value(row.payload.clone())
                .map_err(|_| OutboxError::InvalidCommand)?;
            command::Kind::RemoveWorktree(RemoveWorktree {
                source_workdir: remove.source_workdir,
                path: remove.path,
                branch: remove.branch,
                force: remove.force,
            })
        }
        "resolve_owner_lost" => command::Kind::ResolveOwnerLost(ResolveOwnerLost {}),
        "revoke_secret" => command::Kind::RevokeSecret(canterlot_proto::worker::v1::RevokeSecret {
            request_id: text(&row.payload, "request_id")?,
            conversation_id: row
                .payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| row.conversation_id.map(|id| id.to_string()))
                .ok_or(OutboxError::InvalidCommand)?,
            up_to: row
                .payload
                .get("up_to")
                .and_then(Value::as_u64)
                .ok_or(OutboxError::InvalidCommand)?,
            reason: row
                .payload
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("revoked")
                .to_owned(),
            max_expires_at_ms: row
                .payload
                .get("max_expires_at_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        }),
        "forget_conversation" => {
            let thread_ids = row
                .payload
                .get("thread_ids")
                .and_then(Value::as_array)
                .ok_or(OutboxError::InvalidCommand)?
                .iter()
                .map(|id| id.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .ok_or(OutboxError::InvalidCommand)?;
            let execution_ids = match row.payload.get("execution_ids") {
                None => Vec::new(),
                Some(value) => value
                    .as_array()
                    .ok_or(OutboxError::InvalidCommand)?
                    .iter()
                    .map(|id| id.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
                    .ok_or(OutboxError::InvalidCommand)?,
            };
            command::Kind::ForgetConversation(canterlot_proto::worker::v1::ForgetConversation {
                thread_ids,
                execution_ids,
            })
        }
        "start_inplace_job" => {
            use canterlot_proto::worker::v1::{JobEnvVar, JobLease, StartInPlaceJob};
            let env = row
                .payload
                .get("env")
                .and_then(Value::as_array)
                .map(|pairs| {
                    pairs
                        .iter()
                        .map(|pair| {
                            Ok(JobEnvVar {
                                name: text(pair, "name")?,
                                value: text(pair, "value")?,
                            })
                        })
                        .collect::<Result<Vec<_>, OutboxError>>()
                })
                .transpose()?
                .unwrap_or_default();
            let lease = match text(&row.payload, "lease")?.as_str() {
                "none" => JobLease::None,
                "build" => JobLease::Build,
                "gate" => JobLease::Gate,
                _ => return Err(OutboxError::InvalidCommand),
            };
            command::Kind::StartInPlaceJob(StartInPlaceJob {
                job_id: text(&row.payload, "job_id")?,
                attempt: job_attempt(&row.payload)?,
                workdir: text(&row.payload, "workdir")?,
                shell: text(&row.payload, "shell")?,
                env,
                timeout_seconds: row
                    .payload
                    .get("timeout_seconds")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok())
                    .ok_or(OutboxError::InvalidCommand)?,
                lease: lease as i32,
            })
        }
        "cancel_inplace_job" => {
            command::Kind::CancelInPlaceJob(canterlot_proto::worker::v1::CancelInPlaceJob {
                job_id: text(&row.payload, "job_id")?,
                attempt: job_attempt(&row.payload)?,
            })
        }
        "stage_source" => command::Kind::StageSource(canterlot_proto::worker::v1::StageSource {
            job_id: text(&row.payload, "job_id")?,
            repo: text(&row.payload, "repo")?,
            rev: text(&row.payload, "rev")?,
            domain: text(&row.payload, "domain")?,
            target_machine_id: text(&row.payload, "target_machine_id")?,
            target_root_dir: text(&row.payload, "target_root_dir")?,
            workdir: text(&row.payload, "workdir")?,
            repo_key: text(&row.payload, "repo_key")?,
            attempt: carrier_attempt(&row.payload),
        }),
        "collect_outputs" => {
            command::Kind::CollectOutputs(canterlot_proto::worker::v1::CollectOutputs {
                job_id: text(&row.payload, "job_id")?,
                target_machine_id: text(&row.payload, "target_machine_id")?,
                target_root_dir: text(&row.payload, "target_root_dir")?,
                workdir: text(&row.payload, "workdir")?,
                paths: row
                    .payload
                    .get("paths")
                    .and_then(Value::as_array)
                    .ok_or(OutboxError::InvalidCommand)?
                    .iter()
                    .map(|path| {
                        path.as_str()
                            .map(str::to_owned)
                            .ok_or(OutboxError::InvalidCommand)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                cap_bytes: row
                    .payload
                    .get("cap_bytes")
                    .and_then(Value::as_u64)
                    .ok_or(OutboxError::InvalidCommand)?,
                attempt: carrier_attempt(&row.payload),
            })
        }
        "cleanup_source" => {
            command::Kind::CleanupSource(canterlot_proto::worker::v1::CleanupSource {
                job_id: text(&row.payload, "job_id")?,
                target_machine_id: text(&row.payload, "target_machine_id")?,
                target_root_dir: text(&row.payload, "target_root_dir")?,
                workdir: text(&row.payload, "workdir")?,
                repo_key: text(&row.payload, "repo_key")?,
                domain: text(&row.payload, "domain")?,
                attempt: carrier_attempt(&row.payload),
            })
        }
        "attach_runner" => command::Kind::AttachRunner(canterlot_proto::worker::v1::AttachRunner {
            window_id: text(&row.payload, "window_id")?,
            machine_id: text(&row.payload, "machine_id")?,
            host: text(&row.payload, "host")?,
            host_key_public: text(&row.payload, "host_key_public")?,
            root_dir: text(&row.payload, "root_dir")?,
            max_running: row
                .payload
                .get("max_running")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .ok_or(OutboxError::InvalidCommand)?,
            lease_slots: row
                .payload
                .get("lease_slots")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .ok_or(OutboxError::InvalidCommand)?,
            // Запись без порта — 22: окна ходят на публичный адрес самой машины.
            ssh_port: row
                .payload
                .get("ssh_port")
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or(0),
            prepare_script: row
                .payload
                .get("prepare_script")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }),
        "owner_job_finished" => {
            let hex = row
                .payload
                .get("tail_hex")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !hex.len().is_multiple_of(2) || !hex.is_ascii() {
                return Err(OutboxError::InvalidCommand);
            }
            let tail = (0..hex.len() / 2)
                .map(|at| u8::from_str_radix(&hex[at * 2..at * 2 + 2], 16))
                .collect::<Result<Vec<u8>, _>>()
                .map_err(|_| OutboxError::InvalidCommand)?;
            command::Kind::OwnerJobFinished(canterlot_proto::worker::v1::OwnerJobFinished {
                job_id: text(&row.payload, "job_id")?,
                state: text(&row.payload, "state")?,
                exit_code: row
                    .payload
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .and_then(|code| i32::try_from(code).ok()),
                tail,
                outputs_dir: row
                    .payload
                    .get("outputs_dir")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                outputs_note: row
                    .payload
                    .get("outputs_note")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            })
        }
        "stop_execution" => command::Kind::StopExecution(StopExecution {
            force: match row.payload.get("force") {
                None => false,
                Some(value) => value.as_bool().ok_or(OutboxError::InvalidCommand)?,
            },
        }),
        _ => return Err(OutboxError::InvalidCommand),
    };
    // Отзыв секрета и задачи на месте не привязаны к исполнению: уровень машины.
    let (execution_id, execution_generation) = if matches!(
        row.kind.as_str(),
        "revoke_secret"
            | "forget_conversation"
            | "start_inplace_job"
            | "cancel_inplace_job"
            | "stage_source"
            | "collect_outputs"
            | "cleanup_source"
            | "owner_job_finished"
            | "attach_runner"
    ) {
        (String::new(), 0)
    } else {
        (
            row.execution_id
                .ok_or(OutboxError::InvalidCommand)?
                .to_string(),
            row.execution_generation
                .and_then(|value| u64::try_from(value).ok())
                .ok_or(OutboxError::InvalidCommand)?,
        )
    };
    let command = Command {
        command_id: row.id.to_string(),
        dispatch_attempt: row
            .dispatch_attempt
            .try_into()
            .map_err(|_| OutboxError::InvalidCommand)?,
        execution_id,
        execution_generation,
        kind: Some(kind),
    };
    Ok(command)
}

fn envelope(command: Command) -> ControlDown {
    ControlDown {
        msg: Some(control_down::Msg::Command(command)),
    }
}

/// Захват команды для отправки: свежая строка и признак, что метку поставил
/// именно этот вызов. Метка, поставленная раньше (прошлым соединением,
/// прошлой задачей или прошлым процессом хаба), значит, что команда могла
/// уже уйти в транспорт: такой захват снимать нельзя.
#[derive(sqlx::FromRow)]
pub struct Claim {
    #[sqlx(flatten)]
    pub row: CommandRow,
    pub newly_claimed: bool,
}

/// Команды, по которым агент может начать работу модели вне обычной выдачи ввода.
fn model_work(kind: &str) -> bool {
    matches!(
        kind,
        "goal_command" | "deliver_decision" | "compact_session" | "steer_input"
    )
}

/// Захватывает команду для отправки под замком очереди и возвращает её свежую
/// строку. После захвата правка ввода отклоняется, поэтому payload, прочитанный
/// здесь, уже не может разойтись с отправленным. Для ввода и вливания замок тот
/// же, что у правки, выдачи и квитанций. Команда работы модели берётся под тем же
/// замком, что и откат разговора: либо откат видит захват и отказывает, либо захват
/// видит откат и гасит команду.
pub async fn claim_for_send(pool: &PgPool, row: &CommandRow) -> Result<Option<Claim>, sqlx::Error> {
    claim_for_send_inner(pool, row, None, None).await
}

/// Захват с перепроверкой нативного форка на соединении, которое будет исполнять команду.
/// Возможности нужны именно его: ветка, созданная при одном воркере, может уйти другому.
pub async fn claim_for_send_with_capabilities(
    pool: &PgPool,
    row: &CommandRow,
    capabilities: &[String],
) -> Result<Option<Claim>, sqlx::Error> {
    claim_for_send_inner(pool, row, Some(capabilities), None).await
}

/// Захват с доверенным контекстом именованной пары: на фактической выдаче и
/// после переподключения назначение заново сверяется с текущим объявлением,
/// источником, ценой, политикой и целью, а не только с полезной нагрузкой.
pub async fn claim_for_send_for_named_context(
    pool: &PgPool,
    row: &CommandRow,
    capabilities: &[String],
    context: crate::go_named::NamedValidationContext,
) -> Result<Option<Claim>, sqlx::Error> {
    claim_for_send_inner(pool, row, Some(capabilities), Some(context)).await
}

async fn stable_claim_snapshot(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<Option<crate::quota_identity::QuotaSnapshot>, sqlx::Error> {
    for _ in 0..4 {
        if let Some(snapshot) =
            crate::quota_snapshot::load_snapshot_guarded_in_tx(&mut *conn, owner_id).await?
        {
            return Ok(Some(snapshot));
        }
    }
    Ok(None)
}

async fn claim_for_send_inner(
    pool: &PgPool,
    row: &CommandRow,
    capabilities: Option<&[String]>,
    named_context: Option<crate::go_named::NamedValidationContext>,
) -> Result<Option<Claim>, sqlx::Error> {
    let id = row.id;
    let attempt = row.dispatch_attempt;
    let caller_machine = row.machine_id;
    let capabilities = capabilities.map(<[String]>::to_vec);
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            // Снимок вызывающего — только подсказка, а не основание решений: строка
            // могла замениться или поправиться после чтения в обходе выдачи. Сначала
            // читается текущая команда, под живой очередью перечитывается под замком,
            // и все решения ниже принимаются по второй, захваченной версии. Изменилась
            // она между чтениями — захват откладывается до следующего обхода.
            struct Fresh {
                kind: String,
                machine_id: Uuid,
                conversation_id: Option<Uuid>,
                execution_id: Option<Uuid>,
                execution_generation: Option<i64>,
                payload: Option<Value>,
                exec_conversation: Option<Uuid>,
                exec_generation: Option<i64>,
                exec_machine: Option<Uuid>,
                claimed_at: Option<chrono::DateTime<chrono::Utc>>,
                guarded_cmd: bool,
                guarded_exec: bool,
            }
            async fn fresh_command(
                conn: &mut PgConnection,
                id: Uuid,
                attempt: i32,
                lock: bool,
            ) -> Result<Option<Fresh>, sqlx::Error> {
                // До замка читаются только идентичности: полная полезная нагрузка
                // нужна лишь захваченной строке, ради неё второе чтение и делается.
                // Захваченное чтение одним запросом присоединяет исполнение, его
                // машину и признаки защиты обоих разговоров: замком держится только
                // строка команды (`for update of c`), присоединённое лишь сверяется.
                let row = if lock {
                    sqlx::query(
                        "select c.kind,c.machine_id,c.conversation_id,c.execution_id,\
                         c.execution_generation,c.dispatch_claimed_at,c.payload,e.conversation_id exec_conversation,\
                         e.generation exec_generation,ec.machine_id exec_machine,\
                         g1.child_conversation_id is not null guarded_cmd,\
                         g2.child_conversation_id is not null guarded_exec \
                           from commands c \
                           left join executions e on e.id=c.execution_id \
                           left join conversations ec on ec.id=e.conversation_id \
                           left join guarded_copy_bindings g1 \
                                  on g1.child_conversation_id=c.conversation_id \
                           left join guarded_copy_bindings g2 \
                                  on g2.child_conversation_id=e.conversation_id \
                          where c.id=$1 and c.dispatch_attempt=$2 \
                            and c.delivery_state='pending' for update of c",
                    )
                    .bind(id)
                    .bind(attempt)
                    .fetch_optional(&mut *conn)
                    .await?
                } else {
                    sqlx::query(
                        "select kind,machine_id,conversation_id,execution_id,execution_generation \
                           from commands where id=$1 and dispatch_attempt=$2 \
                           and delivery_state='pending'",
                    )
                    .bind(id)
                    .bind(attempt)
                    .fetch_optional(&mut *conn)
                    .await?
                };
                match row {
                    Some(row) => Ok(Some(Fresh {
                        kind: row.try_get("kind")?,
                        machine_id: row.try_get("machine_id")?,
                        conversation_id: row.try_get("conversation_id")?,
                        execution_id: row.try_get("execution_id")?,
                        execution_generation: row.try_get("execution_generation")?,
                        payload: if lock {
                            Some(row.try_get("payload")?)
                        } else {
                            None
                        },
                        exec_conversation: if lock {
                            row.try_get("exec_conversation")?
                        } else {
                            None
                        },
                        exec_generation: if lock {
                            row.try_get("exec_generation")?
                        } else {
                            None
                        },
                        exec_machine: if lock {
                            row.try_get("exec_machine")?
                        } else {
                            None
                        },
                        claimed_at: if lock {
                            row.try_get("dispatch_claimed_at")?
                        } else {
                            None
                        },
                        guarded_cmd: lock && row.try_get::<bool, _>("guarded_cmd")?,
                        guarded_exec: lock && row.try_get::<bool, _>("guarded_exec")?,
                    })),
                    None => Ok(None),
                }
            }
            let Some(current) = fresh_command(&mut *conn, id, attempt, false).await? else {
                return Ok(None);
            };
            // Пары выдачи берутся до очереди: резерв и порог успевают проснуться,
            // пока команда ждёт, а под очередью чужие строки провайдера не ждутся.
            // Именованные запуск, ввод и вливание тоже читают факты пары в
            // проверке назначения, поэтому их пара берётся здесь для всех трёх
            // видов команд до очереди и строки команды.
            let mut prelocked_named_pair: Option<(Uuid, String)> = None;
            if crate::go_named::is_named_command_kind(&current.kind) {
                let Some(conversation_id) = current.conversation_id else {
                    return Ok(None);
                };
                let owner_id: Option<Uuid> = sqlx::query_scalar(
                    "select owner_id from conversations where id=$1",
                )
                .bind(conversation_id)
                .fetch_optional(&mut *conn)
                .await?;
                let Some(owner_id) = owner_id else {
                    return Ok(None);
                };
                crate::conversations::lock_owner(&mut *conn, owner_id).await?;
                let machine: Option<Uuid> = sqlx::query_scalar(
                    "select id from machines where id=$1 and owner_id=$2 for no key update",
                )
                .bind(current.machine_id)
                .bind(owner_id)
                .fetch_optional(&mut *conn)
                .await?;
                if machine.is_none() {
                    return Ok(None);
                }
                let Some(pair) =
                    crate::go_named::named_pair_for_command_in_tx(&mut *conn, id).await?
                else {
                    return Ok(None);
                };
                if pair.0 != owner_id {
                    return Ok(None);
                }
                crate::go_usage::lock_poll_pair_in_tx(&mut *conn, pair.0, &pair.1).await?;
                prelocked_named_pair = Some(pair);
            }
            if current.kind == "deliver_input" {
                let prep: Option<(Uuid, Uuid, String, String, Option<String>)> = sqlx::query_as(
                    "select conv.owner_id, c.machine_id, conv.harness, conv.model,
                            nullif(c.payload->'settings'->>'model','')
                       from commands c join conversations conv on conv.id=c.conversation_id
                      where c.id=$1",
                )
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
                let Some((owner_id, machine_id, harness, model, settings_model)) = prep else {
                    return Ok(None);
                };
                let pending = settings_model.is_some();
                let sent_model = settings_model.unwrap_or(model);
                let Some(snapshot) = stable_claim_snapshot(&mut *conn, owner_id).await? else {
                    return Ok(None);
                };
                let delivery = crate::limits_exemption::resolve_command_from_snapshot(
                    &snapshot,
                    owner_id,
                    machine_id,
                    &harness,
                    &sent_model,
                    pending,
                );
                match &delivery.identity {
                    crate::quota_identity::QuotaIdentity::Subscription { pair, .. } => {
                        crate::limits::share_provider(
                            &mut *conn,
                            &pair.subscription,
                            &pair.account,
                        )
                        .await?;
                    }
                    crate::quota_identity::QuotaIdentity::LegacyUnknown { .. } => {
                        if let Some(provider) = canterlot_proto::harness::provider_of(&harness) {
                            crate::limits::share_provider(
                                &mut *conn,
                                provider,
                                &delivery.account,
                            )
                            .await?;
                        }
                    }
                    _ => {}
                }
            }
            let lock_queue = current.kind == "deliver_input"
                || model_work(&current.kind)
                || current.kind == "start_execution"
                || crate::go_named::is_named_command_kind(&current.kind);
            let mut admission_queue: Option<crate::delivery::LockedQueue> = None;
            if lock_queue && let Some(cid) = current.conversation_id {
                admission_queue = sqlx::query_as(
                    "select * from queue_state where conversation_id = $1 for update",
                )
                .bind(cid)
                .fetch_optional(&mut *conn)
                .await?;
            }
            let Some(locked) = fresh_command(&mut *conn, id, attempt, true).await? else {
                return Ok(None);
            };
            // Идентичности двух чтений обязаны совпасть: очередь бралась по первому,
            // а решения — по захваченному. Сама полезная нагрузка захваченной строки
            // при этом авторитетна: правка ввода под той же очередью могла вклиниться
            // между чтениями законно, и захват тогда уносит уже исправленный текст.
            if locked.kind != current.kind
                || locked.machine_id != current.machine_id
                || locked.conversation_id != current.conversation_id
                || locked.execution_id != current.execution_id
                || locked.execution_generation != current.execution_generation
            {
                return Ok(None);
            }
            let kind = locked.kind;
            let first_claim = locked.claimed_at.is_none();
            if wake_delivery(&kind)
                && wake_target(conn, id).await?.is_some_and(|target| target.revoked)
            {
                return Ok(None);
            }
            let machine_id = locked.machine_id;
            let conversation_id = locked.conversation_id;
            let execution_id = locked.execution_id;
            let execution_generation = locked.execution_generation;
            let payload = locked.payload;
            if kind == "start_inplace_job"
                && first_claim
                && let Some(block) =
                    crate::maintenance::active_block_in_tx(&mut *conn, machine_id).await?
            {
                tracing::info!(
                    kind = "maintenance_start_withheld",
                    command_id = %id,
                    machine_id = %machine_id,
                    round = block.round,
                    operation_id = %block.operation_id,
                    reason = %block.reason,
                    "pending job start withheld by maintenance fence"
                );
                return Ok(None);
            }
            if crate::go_named::is_named_command_kind(&kind) {
                let Some(named_context) = named_context.as_ref() else {
                    return Ok(None);
                };
                let Some(current_pair) =
                    crate::go_named::named_pair_for_command_in_tx(&mut *conn, id).await?
                else {
                    return Ok(None);
                };
                if Some(&current_pair) != prelocked_named_pair.as_ref() {
                    return Ok(None);
                }
                if crate::go_policy::settle_released_retired_command_in_tx(&mut *conn, id).await? {
                    return Ok(None);
                }
                let payload_ref = payload.as_ref().unwrap_or(&Value::Null);
                match crate::go_named::verify_command_binding_in_tx(
                    &mut *conn,
                    id,
                    &kind,
                    payload_ref,
                    named_context,
                    locked.claimed_at.is_none(),
                )
                .await?
                {
                    Some(crate::go_named::Forecast::Allow) => {},
                    Some(crate::go_named::Forecast::Defer) => {
                        if let Some(conversation_id) = conversation_id {
                            crate::delivery::control::wake::apply_local_quota_block_in_tx(
                                conn, conversation_id, id, attempt,
                                crate::delivery::control::wake::LocalBlock::NamedForecast,
                            ).await?;
                        }
                        return Ok(None);
                    }
                    None => {
                        // Доказанно невыданная устаревшая именованная выдача снимается
                        // здесь же, под уже взятыми владельцем, парой, очередью и командой.
                        if kind == "go_input"
                            && let Some(conversation_id) = conversation_id
                        {
                            crate::go_named::settle_unissued_stale_named_in_tx(
                                &mut *conn,
                                conversation_id,
                                Uuid::now_v7(),
                            )
                            .await?;
                        }
                        return Ok(None);
                    }
                }
            }
            // Защищённая копия: ни одна старая команда не уходит воркеру и не
            // переписывается в текстовый путь. Проверка стоит раньше перепроверки
            // старта, которая иначе переписала бы рецепт. Команды остановки, отзыва
            // и уборки пропускаются: они работу не начинают, а только прекращают её
            // или убирают файлы при удалении разговора.
            let protective = matches!(
                kind.as_str(),
                "interrupt"
                    | "stop_execution"
                    | "withdraw_input"
                    | "cancel_input"
                    | "resolve_owner_lost"
                    | "forget_conversation"
                    | "remove_worktree"
            );
            if !protective {
                // Разговор в полезной нагрузке обязан совпадать со строкой команды, а
                // нечитаемый присутствующий разговор — не «отсутствует»: расхождение
                // и порча означают подменённую строку, а не повод гадать, чья она.
                let payload_conversation = match payload
                    .as_ref()
                    .and_then(|value| value.get("conversation_id"))
                {
                    None => None,
                    Some(value) => match value.as_str().and_then(|text| Uuid::parse_str(text).ok())
                    {
                        Some(parsed) => Some(parsed),
                        None => return Ok(None),
                    },
                };
                if payload_conversation.is_some() && payload_conversation != conversation_id {
                    return Ok(None);
                }
                // Команды с исполнением сверяются ещё и по нему: внешние ключи
                // разговора и исполнения независимы, и чужой разговор в строке не
                // должен маскировать исполнение защищённого ребёнка. Машина в строке
                // обязана быть той, чьё соединение захватывает команду, иначе она
                // уйдёт не тому воркеру.
                let execution_targeted = kind == "start_execution"
                    || kind == "deliver_input"
                    || model_work(&kind)
                    || crate::go_named::is_named_command_kind(&kind);
                if execution_targeted && machine_id != caller_machine {
                    return Ok(None);
                }
                if execution_targeted && execution_id.is_some() {
                    // Владелец исполнения обязан быть тем же разговором, что назван
                    // в строке: внешние ключи независимы, и расхождение двух
                    // необязательных владельцев адресует работу чужому исполнению —
                    // недопустимо при любом признаке защиты. Машина и поколение
                    // сверяются там же, в захваченном чтении.
                    let Some(exec_conversation) = locked.exec_conversation else {
                        return Ok(None);
                    };
                    if conversation_id.is_some() && conversation_id != Some(exec_conversation) {
                        return Ok(None);
                    }
                    if locked.exec_machine != Some(machine_id)
                        || (execution_generation.is_some()
                            && execution_generation != locked.exec_generation)
                    {
                        return Ok(None);
                    }
                }
                if locked.guarded_cmd || (execution_targeted && locked.guarded_exec) {
                    return Ok(None);
                }
            }
            // Согласие на подсказку перечитывается перед самой отправкой: пока запуск ждал,
            // владелец мог выключить его и включить снова. Новая ревизия старую не оживляет,
            // а снятое разрешение не отменяет обычный запуск — из команды уходит только поле.
            if kind == "start_execution"
                && let (Some(conversation_id), Some(payload)) = (conversation_id, payload.as_ref())
                && payload.get("inline_suggestion_revision").is_some()
            {
                let requested = payload
                    .get("inline_suggestion_revision")
                    .and_then(Value::as_i64);
                let allowed = match requested {
                    Some(revision) => {
                        crate::suggestion_consent::revision_still_allowed(
                            &mut *conn,
                            conversation_id,
                            revision,
                        )
                        .await?
                    }
                    None => false,
                };
                if !allowed {
                    sqlx::query(
                        "update commands set payload = payload - 'inline_suggestion_revision'
                          where id = $1",
                    )
                    .bind(id)
                    .execute(&mut *conn)
                    .await?;
                    tracing::info!(
                        kind = "inline_suggestion_withheld",
                        command_id = %id,
                        "consent changed before the pending start was sent"
                    );
                }
            }
            // Перепроверка старта с рецептом форка. Свежий захват ещё не уходил воркеру:
            // его payload можно поправить на месте. Повторный захват мог уже дойти до
            // воркера, и живое исполнение применило именно то, что было в старом payload:
            // переписанный путь или точка разошлись бы с настоящим стартом. Поэтому
            // повторный захват не меняет ни рецепт, ни путь ветки: воркер применит
            // выданное или откажет, а сверка закроет исполнение; новый путь требует
            // нового исполнения.
            if kind == "start_execution"
                && let Some(conversation_id) = conversation_id
                && payload.as_ref().is_some_and(|value| {
                    value.get("multiple_choice_root").and_then(Value::as_bool) == Some(true)
                })
            {
                let eligible =
                    crate::multiple_choice::eligible_in_tx(&mut *conn, conversation_id).await?;
                if !eligible {
                    sqlx::query(
                        "update commands set payload = payload - 'multiple_choice_root'
                          where id = $1",
                    )
                    .bind(id)
                    .execute(&mut *conn)
                    .await?;
                }
            }
            if kind == "deliver_input"
                && payload.as_ref().is_some_and(|value| {
                    value.get("direct_owner_input").and_then(Value::as_bool) == Some(true)
                })
            {
                let input_id = payload
                    .as_ref()
                    .and_then(|value| value.get("input_id"))
                    .and_then(Value::as_str)
                    .and_then(|raw| Uuid::parse_str(raw).ok());
                let eligible = match (conversation_id, input_id) {
                    (Some(conversation_id), Some(input_id)) => {
                        crate::multiple_choice::eligible_in_tx(&mut *conn, conversation_id).await?
                            && sqlx::query_scalar::<_, bool>(
                                "select i.direct_owner_input
                                   from inputs i
                                  where i.id = $1 and i.command_id = $2",
                            )
                            .bind(input_id)
                            .bind(id)
                            .fetch_optional(&mut *conn)
                            .await?
                            .unwrap_or(false)
                    }
                    _ => false,
                };
                if !eligible {
                    sqlx::query(
                        "update commands set payload = payload - 'direct_owner_input'
                          where id = $1",
                    )
                    .bind(id)
                    .execute(&mut *conn)
                    .await?;
                }
            }
            if kind == "start_execution"
                && let Some(conversation_id) = conversation_id
            {
                let pending: Option<(bool, bool)> = sqlx::query_as(
                    "select dispatch_claimed_at is null, payload ? 'fork_recipe' from commands
                      where id=$1 and dispatch_attempt=$2 and delivery_state='pending'
                      for update",
                )
                .bind(id)
                .bind(attempt)
                .fetch_optional(&mut *conn)
                .await?;
                if pending == Some((true, true)) {
                    let Some(capabilities) = capabilities.as_deref() else {
                        // Возможности соединения неизвестны: пусть команда достанется
                        // следующему обходу, а не перепроверке против пустого набора.
                        return Ok(None);
                    };
                    if crate::branches::revalidate_start_in_tx(
                        &mut *conn,
                        conversation_id,
                        capabilities,
                    )
                    .await?
                    .is_some()
                    {
                        // Ветка стала текстовой: рецепт больше не отправляется ни этой
                        // выдачей, ни повторной. Путь в ветке уже переписан перепроверкой.
                        sqlx::query(
                            "update commands set payload = payload - 'fork_recipe' where id=$1",
                        )
                        .bind(id)
                        .execute(&mut *conn)
                        .await?;
                    }
                }
            }
            if model_work(&kind)
                && let Some(execution_id) = execution_id
                && crate::rewinds::model_work_blocked(conn, execution_id).await?
            {
                withhold(conn, id, &kind, attempt).await?;
                return Ok(None);
            }
            let mut stamped_assignment = false;
            if kind == "deliver_input" && locked.claimed_at.is_none() {
                let Some(conversation_id) = conversation_id else {
                    return Ok(None);
                };
                let conv: Option<(Uuid, Uuid, String, String)> = sqlx::query_as(
                    "select owner_id, machine_id, harness, model
                       from conversations where id=$1",
                )
                .bind(conversation_id)
                .fetch_optional(&mut *conn)
                .await?;
                let Some((owner_id, conv_machine, harness, current_model)) = conv else {
                    return Ok(None);
                };
                if conv_machine != machine_id {
                    return Ok(None);
                }
                let settings_model = payload
                    .as_ref()
                    .and_then(|value| value.get("settings"))
                    .and_then(|settings| settings.get("model"))
                    .and_then(Value::as_str)
                    .filter(|model| !model.is_empty())
                    .map(str::to_owned);
                let pending = settings_model.is_some();
                let sent_model = settings_model.unwrap_or(current_model);
                let Some(snapshot) = stable_claim_snapshot(&mut *conn, owner_id).await? else {
                    return Ok(None);
                };
                let delivery = crate::limits_exemption::resolve_command_from_snapshot(
                    &snapshot,
                    owner_id,
                    machine_id,
                    &harness,
                    &sent_model,
                    pending,
                );
                match &delivery.identity {
                    crate::quota_identity::QuotaIdentity::Subscription { pair, .. } => {
                        if !crate::executions::try_share_provider(
                            &mut *conn,
                            &pair.subscription,
                            &pair.account,
                        )
                        .await?
                        {
                            return Ok(None);
                        }
                    }
                    crate::quota_identity::QuotaIdentity::LegacyUnknown { .. } => {
                        if let Some(provider) = canterlot_proto::harness::provider_of(&harness)
                            && !crate::executions::try_share_provider(
                                &mut *conn,
                                provider,
                                &delivery.account,
                            )
                            .await?
                        {
                            return Ok(None);
                        }
                    }
                    _ => {}
                }
                let Some(queue) = admission_queue.as_ref() else {
                    return Ok(None);
                };
                let requires_assignment = matches!(
                    &delivery.identity,
                    crate::quota_identity::QuotaIdentity::Subscription { .. }
                        | crate::quota_identity::QuotaIdentity::Outside { .. }
                );
                if requires_assignment && (execution_id.is_none() || execution_generation.is_none())
                {
                    return Ok(None);
                }
                let now: chrono::DateTime<chrono::Utc> =
                    sqlx::query_scalar("select clock_timestamp()")
                        .fetch_one(&mut *conn)
                        .await?;
                let context = crate::crunch::ClaimQuotaContext {
                    owner_id,
                    conversation_id,
                    command_id: id,
                    dispatch_attempt: attempt,
                    machine_id,
                    execution_id: execution_id.unwrap_or_default(),
                    execution_generation: execution_generation.unwrap_or_default(),
                    harness: &harness,
                    sent_model: &sent_model,
                    pending,
                    queue,
                    snapshot: &snapshot,
                    now,
                };
                match crate::crunch::decide_claim_in_tx(&mut *conn, &context).await? {
                    crate::crunch::ClaimQuotaDecision::Allow {
                        assignment: Some(assignment),
                    } => match crate::quota_store::record_dispatch_assignment_in_tx(
                        &mut *conn,
                        assignment.as_ref(),
                    )
                    .await
                    {
                        Ok(_) => stamped_assignment = true,
                        Err(crate::quota_store::QuotaStoreError::Db(error)) => return Err(error),
                        Err(crate::quota_store::QuotaStoreError::AssignmentConflict) => {
                            // Захват этой попытки ранее был снят только после доказанной
                            // неотправки. Новая цель/привязка не должна молча пропускать
                            // команду навсегда: возвращаем тот же ввод на новую попытку,
                            // сохраняя прежнюю неизменяемую печать в истории.
                            apply_input_receipt_in_tx(
                                &mut *conn,
                                id,
                                attempt,
                                InputReceipt::DispatchBlocked {
                                    reason: "assignment_changed".into(),
                                    hold: None,
                                },
                                Uuid::now_v7(),
                            )
                            .await?;
                            return Ok(None);
                        }
                        Err(_) => return Ok(None),
                    },
                    crate::crunch::ClaimQuotaDecision::Allow { assignment: None } => {
                        let proven = crate::quota_store::proven_unsent_through_in_tx(
                            &mut *conn, id,
                        )
                        .await?
                        .unwrap_or(0);
                        if attempt <= proven {
                            // Попытка уже была доказанно снята после печати; старый путь
                            // не должен отправлять её повторно под тем же номером, иначе
                            // старая неизменяемая печать снова станет кандидатом на факт.
                            apply_input_receipt_in_tx(
                                &mut *conn,
                                id,
                                attempt,
                                InputReceipt::DispatchBlocked {
                                    reason: "released_attempt_reused".into(),
                                    hold: None,
                                },
                                Uuid::now_v7(),
                            )
                            .await?;
                            return Ok(None);
                        }
                    }
                    crate::crunch::ClaimQuotaDecision::Blocked { reason, hold } => {
                        crate::delivery::control::wake::apply_local_quota_block_in_tx(
                            conn, conversation_id, id, attempt,
                            crate::delivery::control::wake::LocalBlock::Ordinary { reason, hold },
                        ).await?;
                        return Ok(None);
                    }
                }
            }
            let claimed = sqlx::query_as::<_, Claim>(
                "with prev as (
                     select id, dispatch_claimed_at from commands
                     where id = $1 and dispatch_attempt = $2 and delivery_state = 'pending'
                     for update
                 )
                 update commands c set
                   dispatch_claimed_at = coalesce(c.dispatch_claimed_at, now()),
                   proven_unsent_through = case
                     when $3::bool and c.dispatch_attempt > 0
                          and c.proven_unsent_through >= c.dispatch_attempt
                     then c.dispatch_attempt - 1
                     else c.proven_unsent_through end
                 from prev where c.id = prev.id
                 returning c.id, c.machine_id, c.conversation_id, c.execution_id,
                           c.execution_generation, c.kind, c.payload, c.dispatch_attempt,
                           prev.dispatch_claimed_at is null as newly_claimed",
            )
            .bind(id)
            .bind(attempt)
            .bind(stamped_assignment)
            .fetch_optional(&mut *conn)
            .await?;
            if stamped_assignment && claimed.is_none() {
                return Err(sqlx::Error::Protocol(
                    "dispatch assignment lost its first claim".into(),
                ));
            }
            Ok(claimed)
        })
    })
    .await
}

/// Гасит команду работы модели, которую отгороженное исполнение получать не должно. Ввод
/// вливания остаётся в очереди, решение закрывает свой запрос.
async fn withhold(
    conn: &mut sqlx::PgConnection,
    id: Uuid,
    kind: &str,
    attempt: i32,
) -> Result<(), sqlx::Error> {
    match kind {
        "steer_input" => {
            apply_input_receipt_in_tx(
                &mut *conn,
                id,
                attempt,
                InputReceipt::DispatchDeferred {
                    reason: "rewound".into(),
                },
                Uuid::now_v7(),
            )
            .await?;
        }
        "deliver_decision" => {
            crate::requests::fail_decision_command_in_tx(
                &mut *conn,
                id,
                attempt,
                "rewound",
                Uuid::now_v7(),
            )
            .await?;
        }
        _ => {}
    }
    sqlx::query(
        "update commands set delivery_state='completed',completed_at=coalesce(completed_at,now()),
                result=coalesce(result,jsonb_build_object('status','superseded'))
          where id=$1 and delivery_state<>'completed'",
    )
    .bind(id)
    .execute(conn)
    .await?;
    Ok(())
}

fn wake_delivery(kind: &str) -> bool {
    matches!(
        kind,
        "deliver_input" | "go_input" | "steer_input" | "go_steer"
    )
}

#[derive(sqlx::FromRow)]
struct WakeTarget {
    base_command: Uuid,
    verified: bool,
    revoked: bool,
}

async fn wake_target(
    conn: &mut sqlx::PgConnection,
    id: Uuid,
) -> Result<Option<WakeTarget>, sqlx::Error> {
    sqlx::query_as(
        "select i.command_id as base_command, i.quota_wake_job_id is not null as verified,
                i.quota_wake_revoked_at is not null as revoked
           from commands c join inputs i on i.command_id=
                case when c.kind in ('steer_input','go_steer','withdraw_input','cancel_input')
                     then c.target_command_id else c.id end
          where c.id=$1 and i.conversation_id=c.conversation_id",
    )
    .bind(id)
    .fetch_optional(conn)
    .await
}

/// Снимает захват только после доказанного отказа локального транспорта.
async fn release_claim(pool: &PgPool, row: &CommandRow) {
    let id = row.id;
    let attempt = row.dispatch_attempt;
    let conversation_id = row.conversation_id;
    let can_wake = wake_delivery(&row.kind);
    let lock_queue =
        can_wake || model_work(&row.kind) || crate::go_named::is_named_command_kind(&row.kind);
    let result: Result<(), sqlx::Error> = crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            let target = if can_wake {
                wake_target(conn, id)
                    .await?
                    .filter(|target| target.verified)
            } else {
                None
            };
            // Историческая пара назначения может отличаться от текущей пары чата.
            let mut account = None;
            if let Some(target) = &target
                && let Some((owner, pair)) =
                    crate::go_named::named_pair_for_command_in_tx(conn, target.base_command).await?
            {
                crate::go_usage::lock_poll_pair_in_tx(conn, owner, &pair).await?;
                account = Some(pair);
            }
            let mut queue: Option<crate::delivery::LockedQueue> = None;
            if lock_queue && let Some(conversation_id) = conversation_id {
                queue =
                    sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
                        .bind(conversation_id)
                        .fetch_optional(&mut *conn)
                        .await?;
            }
            let changed = sqlx::query(
                "update commands
                    set dispatch_claimed_at = null,
                        proven_unsent_through = case
                          when proven_unsent_through = $2 - 1 and $2 > 0
                          then $2 else proven_unsent_through end
                  where id=$1 and dispatch_attempt=$2 and delivery_state='pending'
                    and dispatch_claimed_at is not null",
            )
            .bind(id)
            .bind(attempt)
            .execute(&mut *conn)
            .await?;
            if changed.rows_affected() == 1
                && let Some(target) = target
                && let Some(queue) = &mut queue
            {
                crate::delivery::control::wake::settle_unissued(
                    conn,
                    queue,
                    account.as_deref(),
                    Some(target.base_command),
                    Uuid::now_v7(),
                )
                .await?;
            }
            Ok(())
        })
    })
    .await;
    if let Err(error) = result {
        tracing::warn!(site = "outbox_release_claim", machine_id = %row.machine_id, command_id = %row.id, error = %crate::dberr::summary(&error), "outbox database operation failed");
    }
}

#[cfg(feature = "testkit")]
pub async fn test_release_claim(pool: &PgPool, row: &CommandRow) {
    release_claim(pool, row).await;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandOff {
    Sent,
    Full,
    Closed,
    Suppressed,
}

/// Отдаёт захваченную команду транспорту. При отказе канала захват снимается,
/// только если его поставил этот же вызов `claim_for_send` (`release`):
/// команда не ушла и её можно отменить.
pub async fn hand_off(
    pool: &PgPool,
    row: &CommandRow,
    command: Command,
    sender: &mpsc::Sender<ControlDown>,
    release: bool,
) -> HandOff {
    hand_off_inner(pool, row, command, sender, release, None).await
}

async fn hand_off_inner(
    pool: &PgPool,
    row: &CommandRow,
    command: Command,
    sender: &mpsc::Sender<ControlDown>,
    fresh: bool,
    session: Option<(&Registry, Uuid)>,
) -> HandOff {
    let outcome = if wake_delivery(&row.kind)
        || matches!(row.kind.as_str(), "withdraw_input" | "cancel_input")
    {
        match hand_off_wake(pool, row, command, sender, session).await {
            Ok(outcome) => outcome,
            Err(error) => {
                // Ошибка проверки не даёт нового доказательства для снятия захвата.
                tracing::warn!(site = "outbox_hand_off_wake", machine_id = %row.machine_id, command_id = %row.id, error = %crate::dberr::summary(&error), "outbox database operation failed");
                return HandOff::Suppressed;
            }
        }
    } else {
        try_send(sender, command)
    };
    if fresh && outcome != HandOff::Sent {
        release_claim(pool, row).await;
    }
    outcome
}

fn try_send(sender: &mpsc::Sender<ControlDown>, command: Command) -> HandOff {
    send_result(sender.try_send(envelope(command)))
}

fn send_result(result: Result<(), mpsc::error::TrySendError<ControlDown>>) -> HandOff {
    match result {
        Ok(()) => HandOff::Sent,
        Err(mpsc::error::TrySendError::Closed(_)) => HandOff::Closed,
        Err(mpsc::error::TrySendError::Full(_)) => HandOff::Full,
    }
}

#[cfg(feature = "testkit")]
pub async fn test_hand_off_before_release(
    pool: &PgPool,
    row: &CommandRow,
    command: Command,
    sender: &mpsc::Sender<ControlDown>,
    session: Option<(&Registry, Uuid)>,
) -> Result<HandOff, sqlx::Error> {
    hand_off_wake(pool, row, command, sender, session).await
}

async fn hand_off_wake(
    pool: &PgPool,
    row: &CommandRow,
    command: Command,
    sender: &mpsc::Sender<ControlDown>,
    session: Option<(&Registry, Uuid)>,
) -> Result<HandOff, sqlx::Error> {
    let Some(wake) = wake_target(&mut *pool.acquire().await?, row.id).await? else {
        return Ok(HandOff::Suppressed);
    };
    if !wake.verified {
        return Ok(try_send(sender, command));
    }
    let Some(conversation_id) = row.conversation_id else {
        return Ok(HandOff::Suppressed);
    };
    // Транзакция только ограждает try_send: захват уже зафиксирован, повторов нет.
    let mut tx = crate::db::begin(pool).await?;
    let queue: Option<crate::delivery::LockedQueue> =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(conversation_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(queue) = queue else {
        return Ok(HandOff::Suppressed);
    };
    let slot = queue.slot()?;
    let steer = matches!(row.kind.as_str(), "steer_input" | "go_steer");
    let protective = matches!(row.kind.as_str(), "withdraw_input" | "cancel_input");
    if protective
        && let Ok((id, attempt)) = target(&row.payload)
        && Uuid::parse_str(&id).ok() == Some(wake.base_command)
        && let Ok(attempt) = i32::try_from(attempt)
    {
        crate::delivery::control::wake::retire_obsolete_controls(
            &mut tx,
            wake.base_command,
            attempt,
        )
        .await?;
    }
    let (slot_input, slot_attempt) = match slot {
        crate::model::RunSlot::Running { input_id } if steer => (input_id, None),
        crate::model::RunSlot::Dispatching { input_id, attempt } if !steer => {
            (input_id, Some(attempt))
        }
        _ => {
            tx.commit().await?;
            return Ok(HandOff::Suppressed);
        }
    };
    let eligible: bool = sqlx::query_scalar(
        "select exists (
            select 1 from commands c join inputs i on i.command_id=$9
             join inputs active on active.id=$10 and active.conversation_id=c.conversation_id
             join commands base on base.id=i.command_id and base.conversation_id=c.conversation_id
             join executions e on e.id=c.execution_id and e.generation=c.execution_generation
                             and e.conversation_id=c.conversation_id
            where c.id=$1 and c.dispatch_attempt=$2 and c.machine_id=$3 and c.conversation_id=$4
              and c.execution_id=$5 and c.execution_generation=$6 and c.kind=$7 and c.payload=$8
              and c.dispatch_claimed_at is not null and c.delivery_state='pending'
              and i.conversation_id=c.conversation_id and i.quota_wake_job_id is not null
              and (
                   ($13 and c.target_command_id=i.command_id and i.id=active.id
                         and i.state in ('dispatched','on_machine')
                         and base.machine_id=c.machine_id and base.execution_id=c.execution_id
                         and base.execution_generation=c.execution_generation
                         and base.dispatch_attempt=$12
                         and c.payload->>'target_command_id'=base.id::text
                         and c.payload->>'target_dispatch_attempt'=$12::int::text)
                   or (not $13 and i.quota_wake_revoked_at is null and e.state='running'
                         and c.payload->>'input_id'=i.id::text
                         and ((not $11 and c.id=base.id and i.id=active.id
                                 and i.state='dispatched' and c.dispatch_attempt=$12)
                              or ($11 and c.target_command_id=base.id and i.state='queued'
                                 and c.payload->>'expected_running_command_id'=active.command_id::text)))
              ))",
    )
    .bind(row.id)
    .bind(row.dispatch_attempt)
    .bind(row.machine_id)
    .bind(conversation_id)
    .bind(row.execution_id)
    .bind(row.execution_generation)
    .bind(&row.kind)
    .bind(&row.payload)
    .bind(wake.base_command)
    .bind(slot_input)
    .bind(steer)
    .bind(slot_attempt)
    .bind(protective)
    .fetch_one(&mut *tx)
    .await?;
    let outcome = if !eligible || (queue.closed && !protective) {
        HandOff::Suppressed
    } else if let Some((registry, connection)) = session {
        use crate::session::CommandSendError;

        match registry.try_send_current_command(row.machine_id, connection, sender, command) {
            Ok(()) => HandOff::Sent,
            Err(CommandSendError::Closed) => HandOff::Closed,
            Err(CommandSendError::Full) => HandOff::Full,
            Err(CommandSendError::Replaced) => HandOff::Suppressed,
        }
    } else {
        try_send(sender, command)
    };
    // После успешного try_send ошибка закрытия транзакции не отзывает кадр.
    if let Err(error) = tx.commit().await {
        tracing::warn!(site = "outbox_wake_commit", machine_id = %row.machine_id, command_id = %row.id, error = %crate::dberr::summary(&error), "outbox database operation failed");
    }
    Ok(outcome)
}

pub async fn run(
    pool: PgPool,
    registry: Registry,
    timers: HubTimers,
    shutdown: watch::Receiver<bool>,
) {
    run_with_limits(
        pool,
        registry,
        timers,
        crate::config::LimitsConfig::default(),
        shutdown,
    )
    .await;
}

pub async fn run_with_limits(
    pool: PgPool,
    registry: Registry,
    timers: HubTimers,
    limits: crate::config::LimitsConfig,
    shutdown: watch::Receiver<bool>,
) {
    run_with_limits_and_authority(
        pool,
        registry,
        timers,
        limits,
        Arc::new(crate::go_named::ClosedNamedAuthority),
        shutdown,
    )
    .await;
}

/// Явная инъекция шва политики для фоновой выдачи: по умолчанию закрытый шов.
pub async fn run_with_limits_and_authority(
    pool: PgPool,
    registry: Registry,
    timers: HubTimers,
    limits: crate::config::LimitsConfig,
    authority: Arc<dyn crate::go_named::NamedAuthority>,
    shutdown: watch::Receiver<bool>,
) {
    let restarts = Arc::new(Mutex::new(HashMap::new()));
    crate::singleton::local(&pool, "outbox", shutdown.clone(), |children| {
        run_senders(SenderContext {
            pool: pool.clone(),
            registry: registry.clone(),
            timers: timers.clone(),
            shutdown: shutdown.clone(),
            restarts: restarts.clone(),
            stale_after: limits.stale_after,
            authority: authority.clone(),
            children,
        })
    })
    .await;
}

async fn run_senders(context: SenderContext) {
    let mut shutdown = context.shutdown.clone();
    let mut changes = context.registry.subscribe_changes();
    let pool = context.pool.clone();
    let timers = &context.timers;
    let mut sweep = tokio::time::interval(timers.dispatch_sweep);
    sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut listener: Option<PgListener> = None;
    let mut workers: HashMap<Uuid, mpsc::Sender<()>> = HashMap::new();
    loop {
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => break,
            change = changes.recv() => match change {
                Ok((machine, Availability::Available)) => wake_machine(machine, &context, &mut workers),
                Err(broadcast::error::RecvError::Lagged(_)) => { sweep.reset_immediately(); },
                _ => {},
            },
            notification = async { listener.as_mut().expect("listener").recv().await }, if listener.is_some() => {
                match notification {
                    Ok(notification) => if let Ok(machine) = Uuid::parse_str(notification.payload()) {
                        wake_machine(machine, &context, &mut workers);
                    },
                    Err(error) => { listener = None; tracing::warn!(site = "outbox_listener_receive", error = %crate::dberr::summary(&error), "outbox listener failed"); },
                }
            },
            _ = sweep.tick() => {
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown) => break,
                    _ = async {
                        if listener.is_none() {
                            match listen(&pool).await {
                                Ok(connected) => listener = Some(connected),
                                Err(error) => tracing::warn!(site = "outbox_listener_connect", error = %crate::dberr::summary(&error), "outbox listener failed"),
                            }
                        }
                        match sqlx::query_scalar::<_, Uuid>("select distinct machine_id from commands where delivery_state = 'pending'").fetch_all(&pool).await {
                            Ok(machines) => for machine in machines {
                                wake_machine(machine, &context, &mut workers);
                            },
                            Err(error) => tracing::warn!(site = "outbox_sweep", error = %crate::dberr::summary(&error), "pending machine sweep failed"),
                        }
                        workers.retain(|_, worker| !worker.is_closed());
                    } => {},
                }
            },
        }
    }
}

async fn listen(pool: &PgPool) -> Result<PgListener, sqlx::Error> {
    let mut listener = PgListener::connect_with(&crate::db::listener_pool(pool)).await?;
    listener.listen("canterlot_outbox").await?;
    Ok(listener)
}

type RestartKey = (Uuid, Uuid, i32);

#[derive(Clone)]
struct SenderContext {
    children: crate::singleton::Children,
    pool: PgPool,
    registry: Registry,
    timers: HubTimers,
    shutdown: watch::Receiver<bool>,
    /// Сколько раз хабу пришлось перезапускать сеанс машины из-за одной
    /// попытки команды. Живёт дольше задачи машины: иначе повтор после
    /// переподключения выглядел бы первым, а новая попытка — повтором.
    restarts: Arc<Mutex<HashMap<RestartKey, u32>>>,
    stale_after: std::time::Duration,
    authority: Arc<dyn crate::go_named::NamedAuthority>,
}

fn wake_machine(
    machine: Uuid,
    context: &SenderContext,
    workers: &mut HashMap<Uuid, mpsc::Sender<()>>,
) {
    if workers.get(&machine).is_none_or(mpsc::Sender::is_closed) {
        let (tx, rx) = mpsc::channel(1);
        workers.insert(machine, tx);
        context.children.spawn(
            "outbox_machine",
            supervise_machine(context.clone(), machine, rx),
        );
    }
    let _ = workers[&machine].try_send(());
}

struct Sent {
    attempt: i32,
    deadline: Instant,
    resent: bool,
}

/// После просроченной квитанции спрашивает машину дешёвой прикладной пробой:
/// транспорт может быть жив, пока управляющий цикл воркера завис. Проба не
/// задерживает обычный повтор команды, а её тишина разрывает сеанс.
fn spawn_app_probe(
    children: &crate::singleton::Children,
    registry: &Registry,
    machine: Uuid,
    connection: Uuid,
    interval: std::time::Duration,
    wait: std::time::Duration,
) {
    let Some(reservation) = registry.reserve_app_probe(machine, interval) else {
        return;
    };
    tracing::debug!(
        kind = "app_probe",
        machine_id = %machine,
        connection_id = %connection,
        "application liveness probe sent"
    );
    let registry = registry.clone();
    children.spawn("outbox_app_probe", async move {
        let reply = registry.app_probe(machine, wait).await;
        drop(reservation);
        match reply {
            AppProbeReply::Answered => tracing::debug!(
                kind = "app_probe_answered",
                machine_id = %machine,
                connection_id = %connection,
                "application liveness probe answered"
            ),
            AppProbeReply::Timeout => {
                if registry.disconnect_control(machine, connection) {
                    tracing::warn!(
                        kind = "app_probe_timeout",
                        reason = "app_probe_timeout",
                        machine_id = %machine,
                        connection_id = %connection,
                        "application probe timed out; disconnecting control session"
                    );
                }
            }
            AppProbeReply::NoSession => tracing::debug!(
                kind = "app_probe_skipped",
                machine_id = %machine,
                connection_id = %connection,
                reason = "no_session",
                "application liveness probe skipped"
            ),
            AppProbeReply::CapabilityMissing => tracing::debug!(
                kind = "app_probe_skipped",
                machine_id = %machine,
                connection_id = %connection,
                reason = "capability_missing",
                "application liveness probe skipped"
            ),
            AppProbeReply::Busy => tracing::debug!(
                kind = "app_probe_skipped",
                machine_id = %machine,
                connection_id = %connection,
                reason = "busy",
                "application liveness probe skipped"
            ),
        }
    });
}

async fn supervise_machine(context: SenderContext, machine: Uuid, mut wake: mpsc::Receiver<()>) {
    use futures_util::FutureExt;
    let pauses = crate::singleton::Backoff::default();
    let mut pause = pauses.initial;
    let mut retry = false;
    loop {
        let started = Instant::now();
        let attempt = run_machine(context.clone(), machine, &mut wake, retry);
        if std::panic::AssertUnwindSafe(attempt)
            .catch_unwind()
            .await
            .is_ok()
        {
            return;
        }
        // Только эта машина перечитает pending с прежними id и номерами попыток.
        // Остальные отправители продолжают ждать свои квитанции.
        if started.elapsed() >= std::time::Duration::from_secs(60) {
            pause = pauses.initial;
        }
        context
            .children
            .pause_after_panic("outbox_machine", pause)
            .await;
        pause = pause.saturating_mul(2).min(pauses.max);
        retry = true;
    }
}

async fn run_machine(
    context: SenderContext,
    machine: Uuid,
    wake: &mut mpsc::Receiver<()>,
    mut retry: bool,
) {
    let SenderContext {
        children,
        pool,
        registry,
        timers,
        mut shutdown,
        restarts,
        stale_after,
        authority,
    } = context;
    if *shutdown.borrow() {
        return;
    }
    let mut sent: HashMap<Uuid, Sent> = HashMap::new();
    let mut session: Option<mpsc::Sender<ControlDown>> = None;
    let mut closing = false;
    loop {
        let deadline = sent
            .values()
            .map(|item| item.deadline)
            .filter(|deadline| *deadline > Instant::now())
            .min()
            .unwrap_or_else(|| Instant::now() + timers.dispatch_sweep);
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => break,
            _ = std::future::ready(()), if retry => retry = false,
            _ = wake.recv() => {},
            _ = tokio::time::sleep_until(deadline) => {},
        }
        let Some((sender, connection, credential)) = registry.command_session(machine) else {
            break;
        };
        let current = Some(sender);
        let changed = match (&session, &current) {
            (Some(previous), Some(current)) => !previous.same_channel(current),
            (None, None) => false,
            _ => true,
        };
        if changed {
            sent.clear();
            session = current.clone();
            closing = false;
        }
        if closing {
            continue;
        }
        let active = async {
            crate::machines::credential_active(&mut *pool.acquire().await?, machine, &credential)
                .await
        }
        .await;
        match active {
            Ok(true) => {}
            Ok(false) => {
                registry.revoke_serialized(machine, connection).await;
                break;
            }
            Err(error) => {
                tracing::warn!(kind = "outbox_database", site = "outbox_credential", %connection, error = %crate::dberr::summary(&error), machine_id = %machine, "credential check failed");
                tokio::time::sleep(timers.dispatch_sweep).await;
                continue;
            }
        }
        let rows = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => break,
            rows = sqlx::query_as::<_, CommandRow>("select * from commands where machine_id = $1 and delivery_state = 'pending' order by created_at, id")
                .bind(machine).fetch_all(&pool) => rows,
        };
        let rows = match rows {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(site = "outbox_pending_commands", machine_id = %machine, %connection, error = %crate::dberr::summary(&error), "outbox database operation failed");
                tokio::select! {
                    _ = wait_for_shutdown(&mut shutdown) => break,
                    _ = tokio::time::sleep(timers.dispatch_sweep) => {},
                }
                continue;
            }
        };
        if rows.is_empty() {
            break;
        }
        let pending: HashSet<_> = rows
            .iter()
            .map(|row| (row.id, row.dispatch_attempt))
            .collect();
        sent.retain(|id, item| pending.contains(&(*id, item.attempt)));
        restarts
            .lock()
            .expect("restart counter lock")
            .retain(|(owner, id, attempt), _| {
                *owner != machine
                    || rows
                        .iter()
                        .any(|row| row.id == *id && row.dispatch_attempt == *attempt)
            });
        let Some(sender) = current else {
            continue;
        };
        let restore_generation: Option<Uuid> =
            sqlx::query_scalar("select restore_generation from installation")
                .fetch_optional(&pool)
                .await
                .inspect_err(|error| tracing::warn!(site = "outbox_generation", machine_id = %machine, %connection, error = %crate::dberr::summary(error), "restore generation unavailable"))
                .ok()
                .flatten();
        let named_context = restore_generation.map(|restore_generation| {
            crate::go_named::NamedValidationContext::with_authority(
                connection,
                restore_generation,
                stale_after,
                authority.clone(),
            )
        });
        for row in rows {
            if let Some(item) = sent.get(&row.id) {
                if item.deadline > Instant::now() {
                    continue;
                }
                let resent = item.resent;
                spawn_app_probe(
                    &children,
                    &registry,
                    machine,
                    connection,
                    timers.app_probe_interval,
                    timers.app_probe_timeout,
                );
                if resent {
                    // Пока проба не ответила, разрыв сеанса преждевременен: тишина
                    // закончится `app_probe_timeout`, ответ — обычным повтором.
                    if registry.app_probe_in_flight(machine) {
                        if let Some(item) = sent.get_mut(&row.id) {
                            item.deadline = Instant::now() + timers.dispatch_sweep;
                        }
                        continue;
                    }
                    // Воркер умеет прикладную пробу: живость канала решает она,
                    // а не число просроченных квитанций. Тишина разорвёт сеанс,
                    // ответ оставит медленную команду в обычном повторе.
                    if !registry.has_capability(machine, crate::session::CAPABILITY_PATH_PROBE_V1) {
                        let restarted = {
                            let mut counts = restarts.lock().expect("restart counter lock");
                            let count = counts
                                .entry((machine, row.id, row.dispatch_attempt))
                                .or_insert(0);
                            *count += 1;
                            *count
                        };
                        // Первый обрыв квитанции — транзиент: медленный, но живой
                        // воркер; рестарт сеанса уже восстановил доставку, поэтому
                        // не будим страж выката. Повтор той же попытки после
                        // рестарта — признак застрявшей доставки.
                        if restarted > 1 {
                            tracing::warn!(
                                kind = "outbox_restart",
                                command_id = %row.id,
                                machine_id = %machine,
                                restarts = restarted,
                                "command receipt timeout repeats"
                            );
                        } else {
                            tracing::info!(
                                kind = "outbox_restart",
                                command_id = %row.id,
                                machine_id = %machine,
                                "command receipt timeout"
                            );
                        }
                        // Пустое сообщение закрывает сеанс внутри gRPC и не попадает в сеть.
                        tokio::select! {
                            biased;
                            _ = wait_for_shutdown(&mut shutdown) => return,
                            _ = sender.send(ControlDown { msg: None }) => {},
                        }
                        sent.clear();
                        closing = true;
                        break;
                    }
                }
            } else if registry.availability(machine) != Availability::Available {
                continue;
            }
            // Запуск ждёт применения отчёта сверки этого сеанса: отчёт снят воркером до
            // запуска, и сверка, увидев исполнение в `starting` без наблюдения, сочла бы
            // живой процесс потерянным (`owner_lost`). Применённая сверка будит outbox.
            if matches!(row.kind.as_str(), "start_execution" | "go_start")
                && !registry.is_reconciled(machine)
            {
                continue;
            }
            // Возможности нужны перепроверке старта с рецептом форка. Соединение могло
            // смениться между чтением строки и захватом: с неизвестными возможностями
            // команду не трогаем, её возьмёт следующий обход.
            let Some(capabilities) = registry.capabilities_for_connection(machine, connection)
            else {
                continue;
            };
            let (row, fresh) = match claim_for_send_inner(
                &pool,
                &row,
                Some(&capabilities),
                named_context.clone(),
            )
            .await
            {
                Ok(Some(claim)) => (claim.row, claim.newly_claimed),
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(site = "outbox_claim", machine_id = %row.machine_id, command_id = %row.id, %connection, error = %crate::dberr::summary(&error), "outbox database operation failed");
                    continue;
                }
            };
            let command = match to_proto_for_connection(&row, &registry, connection) {
                Ok(command) => command,
                Err(OutboxError::SessionChanged) => {
                    // Команда не попала в транспорт: захват не должен держать отмену.
                    if fresh {
                        release_claim(&pool, &row).await;
                    }
                    continue;
                }
                Err(OutboxError::CapabilityMissing) => {
                    // Сеанс команду не поймёт: она не должна висеть вечно.
                    tokio::select! {
                        biased;
                        _ = wait_for_shutdown(&mut shutdown) => return,
                        result = refuse_missing_capability(&pool, &row, fresh) => if let Err(error) = result { tracing::warn!(site = "outbox_refuse_capability", machine_id = %machine, %connection, command_id = %row.id, reason = %error, "command refusal failed"); },
                    }
                    continue;
                }
                Err(error) => {
                    let reason = match error {
                        OutboxError::ResourceLimit => "resource_limit",
                        OutboxError::InvalidCommand => "unsupported_command",
                        OutboxError::CapabilityMissing | OutboxError::SessionChanged => {
                            unreachable!()
                        }
                    };
                    tokio::select! {
                        biased;
                        _ = wait_for_shutdown(&mut shutdown) => return,
                        result = reject(&pool, &row, reason) => if let Err(error) = result { tracing::warn!(site = "outbox_reject", machine_id = %row.machine_id, command_id = %row.id, %connection, error = %crate::dberr::summary(&error), "outbox database operation failed"); },
                    }
                    continue;
                }
            };
            #[cfg(test)]
            crate::background::tests::checkpoint("before_handoff");
            match hand_off_inner(
                &pool,
                &row,
                command,
                &sender,
                fresh,
                Some((&registry, connection)),
            )
            .await
            {
                HandOff::Sent => {
                    #[cfg(test)]
                    crate::background::tests::checkpoint("after_handoff");
                    let resent = sent.contains_key(&row.id);
                    if resent {
                        tracing::info!(kind = "outbox_resend", command_id = %row.id, machine_id = %machine, "command resent");
                    }
                    sent.insert(
                        row.id,
                        Sent {
                            attempt: row.dispatch_attempt,
                            deadline: Instant::now() + timers.command_stored_receipt,
                            resent,
                        },
                    );
                }
                HandOff::Closed => break,
                HandOff::Suppressed => continue,
                HandOff::Full => {
                    if let Some(item) = sent.get_mut(&row.id) {
                        item.deadline = Instant::now() + timers.dispatch_sweep;
                    }
                    break;
                }
            }
        }
    }
}

/// Команда, которую сеанс не поймёт. Не уходившая с хаба (`fresh`) завершается
/// отказом `capability_missing`, как если бы его прислала машина. Ввод или
/// вливание, которые уже уходили прошлому сеансу, могли дойти до агента:
/// приём считается неподтверждённым, решает владелец, повтора нет. Прочие
/// команды прошлого сеанса ждут его итога.
/// Сеанс не поймёт команду: она не должна висеть `pending`. Свежая выдача ввода
/// возвращается в очередь и ждёт сеанса с нужной возможностью (удержание
/// `capability_missing` вычисляет диспетчер). Ввод или вливание, уже уходившие прошлому
/// сеансу, могли дойти до агента: решает владелец. Остальные команды, свежие и
/// повторные, закрываются отказом `capability_missing`.
async fn refuse_missing_capability(
    pool: &PgPool,
    row: &CommandRow,
    fresh: bool,
) -> Result<(), crate::ingest::IngestError> {
    let (kind, id, attempt, machine_id) = (
        row.kind.clone(),
        row.id,
        row.dispatch_attempt,
        row.machine_id,
    );
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            match (kind.as_str(), fresh) {
                ("deliver_input" | "go_input", true) => {
                    apply_input_receipt_in_tx(
                        &mut *conn,
                        id,
                        attempt,
                        InputReceipt::DispatchDeferred {
                            reason: "capability_missing".into(),
                        },
                        Uuid::now_v7(),
                    )
                    .await?;
                    Ok(())
                }
                ("deliver_input" | "go_input" | "steer_input" | "go_steer", false) => {
                    apply_input_receipt_in_tx(
                        &mut *conn,
                        id,
                        attempt,
                        InputReceipt::AcceptanceUndetermined,
                        Uuid::now_v7(),
                    )
                    .await?;
                    Ok(())
                }
                _ => {
                    crate::ingest::apply_command_rejected_in_tx(
                        &mut *conn,
                        machine_id,
                        id,
                        attempt,
                        "capability_missing",
                        Uuid::now_v7(),
                    )
                    .await
                }
            }
        })
    })
    .await
}

async fn reject(pool: &PgPool, row: &CommandRow, reason: &str) -> Result<(), sqlx::Error> {
    let (kind, id, attempt) = (row.kind.clone(), row.id, row.dispatch_attempt);
    let reason = reason.to_owned();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            if kind == "deliver_decision" {
                return crate::requests::fail_decision_command_in_tx(
                    &mut *conn,
                    id,
                    attempt,
                    &reason,
                    Uuid::now_v7(),
                )
                .await;
            }
            if matches!(kind.as_str(), "deliver_input" | "go_input") {
                let outcome = apply_input_receipt_in_tx(
                    &mut *conn,
                    id,
                    attempt,
                    InputReceipt::RejectedBeforeTransmission {
                        reason: reason.clone(),
                    },
                    Uuid::now_v7(),
                )
                .await?;
                if matches!(outcome, ApplyOutcome::Ignored(_)) {
                    return Ok(());
                }
            } else if matches!(kind.as_str(), "steer_input" | "go_steer") {
                let outcome = apply_input_receipt_in_tx(
                    &mut *conn,
                    id,
                    attempt,
                    InputReceipt::ExplicitRejection {
                        reason: reason.clone(),
                    },
                    Uuid::now_v7(),
                )
                .await?;
                if matches!(outcome, ApplyOutcome::Ignored(_)) {
                    return Ok(());
                }
            }
            sqlx::query("update commands set delivery_state = 'completed', completed_at = coalesce(completed_at, now()), result = $2 where id = $1 and dispatch_attempt = $3 and (delivery_state = 'pending' or (kind in ('deliver_input','go_input') and last_status = 'rejected_before_transmission'))")
                .bind(id).bind(json!({"rejected": reason})).bind(attempt).execute(&mut *conn).await?;
            Ok(())
        })
    })
    .await
}

#[cfg(test)]
mod fork_at_tests {
    use super::*;

    fn start_row(harness: &str) -> CommandRow {
        CommandRow {
            id: Uuid::now_v7(),
            machine_id: Uuid::now_v7(),
            conversation_id: Some(Uuid::now_v7()),
            execution_id: Some(Uuid::now_v7()),
            execution_generation: Some(1),
            kind: "start_execution".into(),
            payload: json!({
                "conversation_id": Uuid::now_v7().to_string(),
                "harness": harness,
                "workdir": "/srv/work",
            }),
            dispatch_attempt: 1,
        }
    }

    fn fork_at(command: &Command) -> bool {
        match command.kind.as_ref() {
            Some(command::Kind::StartExecution(start)) => start.fork_at,
            _ => panic!("not a start"),
        }
    }

    fn inline_revision(command: &Command) -> u64 {
        match command.kind.as_ref() {
            Some(command::Kind::StartExecution(start)) => start.inline_suggestion_revision,
            _ => panic!("not a start"),
        }
    }

    /// Ревизия уходит только вместе с возможностью; старый воркер не получает поле.
    fn multiple_choice_root(command: &Command) -> bool {
        match command.kind.as_ref() {
            Some(command::Kind::StartExecution(start)) => start.multiple_choice_root,
            _ => panic!("not a start"),
        }
    }

    fn direct_owner_input(command: &Command) -> bool {
        match command.kind.as_ref() {
            Some(command::Kind::DeliverInput(input)) => input.direct_owner_input,
            _ => panic!("not an input"),
        }
    }

    #[test]
    fn multiple_choice_transport_fields_need_the_negotiated_capability() {
        let mut row = start_row("codex");
        row.payload["multiple_choice_root"] = json!(true);
        let capable = [crate::session::CAPABILITY_CODEX_MULTIPLE_CHOICE_V1.to_owned()];
        assert!(multiple_choice_root(
            &to_proto_with_capability(&row, &capable).unwrap()
        ));
        assert!(!multiple_choice_root(
            &to_proto_with_capability(&row, &[]).unwrap()
        ));

        let mut input = start_row("codex");
        input.kind = "deliver_input".into();
        input.payload = json!({
            "input_id": Uuid::now_v7().to_string(),
            "conversation_id": row.conversation_id.unwrap().to_string(),
            "content": [{"type": "text", "text": "hello"}],
            "direct_owner_input": true,
        });
        assert!(direct_owner_input(
            &to_proto_with_capability(&input, &capable).unwrap()
        ));
        assert!(!direct_owner_input(
            &to_proto_with_capability(&input, &[]).unwrap()
        ));
    }

    #[test]
    fn the_inline_suggestion_revision_needs_the_negotiated_capability() {
        let mut row = start_row("pi");
        row.payload["inline_suggestion_revision"] = json!(7);
        let inline = [crate::session::CAPABILITY_INLINE_NEXT_V1.to_owned()];
        assert_eq!(
            inline_revision(&to_proto_with_capability(&row, &inline).unwrap()),
            7
        );
        assert_eq!(
            inline_revision(&to_proto_with_capability(&row, &[]).unwrap()),
            0
        );
    }

    /// Флаг приходит из согласованной возможности именно этого харнесса.
    #[test]
    fn the_fork_flag_follows_the_negotiated_capability_of_the_start_harness() {
        let claude = [crate::session::CAPABILITY_FORK_AT_V1_CLAUDE_CODE.to_owned()];
        let codex = [crate::session::CAPABILITY_FORK_AT_V1_CODEX.to_owned()];
        let claude_row = start_row("claude_code");
        let codex_row = start_row("codex");
        assert!(fork_at(
            &to_proto_with_capability(&claude_row, &claude).unwrap()
        ));
        assert!(!fork_at(
            &to_proto_with_capability(&claude_row, &codex).unwrap()
        ));
        assert!(!fork_at(
            &to_proto_with_capability(&codex_row, &claude).unwrap()
        ));
        assert!(!fork_at(
            &to_proto_with_capability(&codex_row, &[]).unwrap()
        ));
    }
}
