//! Предложения агента изменить настройки владельца. Агент читает текущее значение и ревизию,
//! предлагает новое значение, а применяет только владелец через HTTP-решение. До применения
//! значение проверяется теми же функциями, что и экран настроек; ревизия защищает от потери
//! правки, сделанной владельцем, пока карточка была открыта.

use canterlot_proto::requests::{DecisionPayload, PermissionBehavior};
use chrono::{DateTime, Duration as TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    config::SessionToolsConfig,
    crunch::JobOutcome,
    delivery::SubmitError,
    events::{self, NewEvent, Scope},
    opencode_catalog::{self, OpenCodeSetting},
    presets::{self, PresetPatch, PresetPurpose, PresetRef},
    requests::{self, RequestKind, RequestState},
    scheduler::ClaimedJob,
};

use super::owner_settings::go_legacy_conversion;
use super::owner_settings::go_native_pair as go_pair;
use super::owner_settings::go_permissions;
use super::owner_settings::go_registration;
use super::{
    Caller, ToolContext, ToolError, ToolErrorCode, origin, owner_settings, routing, send,
    settings_evidence::{self, EvidenceBinding, ProofArg},
    subs, whitelist,
};

/// Карточка живёт сутки; просроченное предложение закрывается без применения.
pub const EXPIRY: TimeDelta = TimeDelta::hours(24);
const HINT_PENDING: &str = "The owner decides in the app; wait for the outcome message.";
/// Предел карточек настроек одного разговора за окно, решённые тоже в счёте.
const PROPOSALS_PER_WINDOW: i64 = 5;
const PROPOSAL_WINDOW: TimeDelta = TimeDelta::hours(1);

/// Всё, что нужно карточке «до → после»: вид настройки, причина и base revision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "setting", rename_all = "snake_case")]
pub enum SettingsProposal {
    Routing {
        before: Option<routing::Policy>,
        after: Option<routing::Policy>,
        reason: String,
        base_revision: i64,
    },
    Whitelist {
        before: Option<Vec<whitelist::WhitelistEntry>>,
        after: Option<Vec<whitelist::WhitelistEntry>>,
        reason: String,
        base_revision: i64,
    },
    Preset {
        preset_id: Uuid,
        title: String,
        before: String,
        after: String,
        reason: String,
        base_revision: i64,
    },
    ProviderBilling(owner_settings::SettingChange),
    LimitDisplay(owner_settings::SettingChange),
    LimitThresholds(owner_settings::SettingChange),
    OwnerReserve(owner_settings::SettingChange),
    Hibernate(owner_settings::SettingChange),
    PromptSuggestions(owner_settings::SettingChange),
    AgentReminders(owner_settings::SettingChange),
    ClaudeAutoMemory(owner_settings::SettingChange),
    DictationTerms(owner_settings::SettingChange),
    Snippet(owner_settings::SettingChange),
    Schedule(owner_settings::SettingChange),
    CloudBudget(owner_settings::SettingChange),
    CloudBlock(owner_settings::SettingChange),
    GoNativePair(owner_settings::SettingChange),
    GoPermissions(owner_settings::SettingChange),
    GoRegistration(owner_settings::SettingChange),
    GoLegacyConversion(owner_settings::SettingChange),
    OpencodeCatalog {
        machine_id: Uuid,
        machine_name: String,
        /// Настройка из приложения; `None` — действуют значения worker.toml.
        before: Option<OpenCodeSetting>,
        after: Option<OpenCodeSetting>,
        /// Значения worker.toml, если машина была на связи.
        local: Option<OpenCodeSetting>,
        models_before: Option<u32>,
        models_after: Option<u32>,
        reason: String,
        base_revision: i64,
    },
}

/// Описание payload для OpenAPI: точный JSON-контракт карточке #200 задаёт `SettingsProposal`.
#[derive(Debug, ToSchema)]
pub struct SettingsChangePayload {
    /// `routing`, `whitelist`, `preset`, `provider_billing`, `limit_display`,
    /// `limit_thresholds`, `owner_reserve`, `hibernate`, `prompt_suggestions`,
    /// `agent_reminders`, `claude_auto_memory`, `dictation_terms`, `snippet`, `schedule`,
    /// `cloud_budget`, `cloud_block` или `opencode_catalog` — дискриминант
    /// `SettingsProposal`.
    pub setting: String,
    pub reason: String,
    pub base_revision: i64,
    /// Текущее значение; у пресета — старый текст, у новой заготовки или расписания — `null`.
    pub before: Value,
    /// Предлагаемое значение; у пресета — новый текст. Форма — как у `canterlot_settings`.
    pub after: Value,
    /// Только для `preset`.
    pub preset_id: Option<Uuid>,
    /// Только для `preset`: название, под которым владелец узнает пресет.
    pub title: Option<String>,
    /// Только для `snippet`: правка этой заготовки; без поля создаётся новая.
    pub snippet_id: Option<Uuid>,
    /// Только для `schedule`: правка этого расписания; без поля создаётся новое.
    pub schedule_id: Option<Uuid>,
    /// Только для `opencode_catalog`: машина и её имя.
    pub machine_id: Option<Uuid>,
    pub machine_name: Option<String>,
    /// Только для `opencode_catalog`: значения worker.toml, когда машина их сообщила.
    pub local: Option<Value>,
    /// Только для `opencode_catalog`: сколько моделей в каталоге сейчас и станет.
    pub models_before: Option<u32>,
    pub models_after: Option<u32>,
}

impl SettingsProposal {
    /// Новая карточка простой настройки: вид задаёт дискриминант payload.
    fn setting(id: owner_settings::SettingId, change: owner_settings::SettingChange) -> Self {
        use owner_settings::SettingId as Id;
        match id {
            Id::ProviderBilling => Self::ProviderBilling(change),
            Id::LimitDisplay => Self::LimitDisplay(change),
            Id::LimitThresholds => Self::LimitThresholds(change),
            Id::OwnerReserve => Self::OwnerReserve(change),
            Id::Hibernate => Self::Hibernate(change),
            Id::PromptSuggestions => Self::PromptSuggestions(change),
            Id::AgentReminders => Self::AgentReminders(change),
            Id::ClaudeAutoMemory => Self::ClaudeAutoMemory(change),
            Id::DictationTerms => Self::DictationTerms(change),
            Id::Snippet => Self::Snippet(change),
            Id::Schedule => Self::Schedule(change),
            Id::CloudBudget => Self::CloudBudget(change),
            Id::CloudBlock => Self::CloudBlock(change),
        }
    }

    fn base_revision(&self) -> i64 {
        match self {
            Self::Routing { base_revision, .. }
            | Self::Whitelist { base_revision, .. }
            | Self::Preset { base_revision, .. }
            | Self::OpencodeCatalog { base_revision, .. } => *base_revision,
            Self::ProviderBilling(change)
            | Self::LimitDisplay(change)
            | Self::LimitThresholds(change)
            | Self::OwnerReserve(change)
            | Self::Hibernate(change)
            | Self::PromptSuggestions(change)
            | Self::AgentReminders(change)
            | Self::ClaudeAutoMemory(change)
            | Self::DictationTerms(change)
            | Self::Snippet(change)
            | Self::Schedule(change)
            | Self::CloudBudget(change)
            | Self::CloudBlock(change)
            | Self::GoNativePair(change)
            | Self::GoPermissions(change)
            | Self::GoRegistration(change)
            | Self::GoLegacyConversion(change) => change.base_revision,
        }
    }
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::with_message(ToolErrorCode::InvalidArguments, message)
}

fn identical() -> ToolError {
    invalid("the proposed value is identical to the current value; nothing to propose")
}

fn pending(id: Uuid) -> Value {
    json!({"request_id": id, "status": "pending_approval", "hint": HINT_PENDING})
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RoutingArgs {
    policy: Option<routing::Policy>,
    reason: String,
    base_revision: i64,
    #[serde(
        default,
        deserialize_with = "settings_evidence::deserialize_read_proof"
    )]
    read_proof: ProofArg,
    operation_key: Option<String>,
}

/// `null` — сброс ко встроенному списку; пропущенное поле не сбрасывает молча.
fn required_nullable<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<whitelist::WhitelistEntry>>, D::Error> {
    Option::deserialize(deserializer)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WhitelistArgs {
    #[serde(deserialize_with = "required_nullable")]
    entries: Option<Vec<whitelist::WhitelistEntry>>,
    reason: String,
    base_revision: i64,
    #[serde(
        default,
        deserialize_with = "settings_evidence::deserialize_read_proof"
    )]
    read_proof: ProofArg,
    operation_key: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetArgs {
    id: String,
    text: String,
    reason: String,
    base_revision: i64,
    #[serde(
        default,
        deserialize_with = "settings_evidence::deserialize_read_proof"
    )]
    read_proof: ProofArg,
    operation_key: Option<String>,
}

struct ProposalBasis {
    binding: EvidenceBinding,
    role_fingerprint: String,
    proof_token: Option<String>,
    operation_key: String,
    intent_hash: String,
}

pub(crate) fn operation_key(explicit: Option<&str>, caller: &Caller) -> Result<String, ToolError> {
    match explicit {
        Some(key) => {
            if key.is_empty() || key.len() > 128 || key.chars().any(|ch| ch.is_control()) {
                return Err(invalid("operation_key must be 1..128 printable characters"));
            }
            Ok(key.to_owned())
        }
        None => Ok(format!("call:{}", caller.call_id)),
    }
}

fn intent_hash(family: &str, target: Value, after: &Value, reason: &str) -> String {
    let normalized_after = if family == "schedule" {
        crate::schedules::agent::without_display(after)
    } else {
        after.clone()
    };
    settings_evidence::hash_json(&json!({
        "family": family,
        "target": target,
        "after": normalized_after,
        "reason": reason,
    }))
}

fn operation_answer(request_id: Uuid, state: &str) -> Value {
    if matches!(state, "open" | "decision_saved") {
        return pending(request_id);
    }
    json!({
        "request_id": request_id,
        "status": state,
        "state": state,
        "replayed": true,
        "hint": "The request already has a saved outcome; read the setting again before a new proposal.",
    })
}

async fn replay_operation(
    conn: &mut PgConnection,
    caller: &Caller,
    role: &owner_settings::RoleProjection,
    operation_key: &str,
    intent_hash: &str,
    access_fingerprint: &str,
) -> Result<Option<Value>, ToolError> {
    let Some(operation) = settings_evidence::load_operation(
        &mut *conn,
        caller.owner_id,
        caller.conversation_id,
        operation_key,
    )
    .await?
    else {
        return Ok(None);
    };
    ensure_can_propose(role)?;
    if operation.intent_hash != intent_hash {
        return Err(invalid(
            "operation_key_conflict: this operation_key was already used for a different settings intent",
        ));
    }
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    if operation.role_fingerprint != role_fingerprint
        || operation.access_fingerprint != access_fingerprint
    {
        return Err(settings_evidence::refresh_error());
    }
    let state = settings_evidence::request_state(&mut *conn, operation.request_id)
        .await?
        .ok_or_else(settings_evidence::refresh_error)?;
    Ok(Some(operation_answer(operation.request_id, &state)))
}

async fn live_access_fingerprint(
    context: &ToolContext,
    caller: &Caller,
    role: &owner_settings::RoleProjection,
    kind: &str,
    resource_id: Option<Uuid>,
    conn: &mut PgConnection,
) -> Result<String, ToolError> {
    match kind {
        "snippet" | "schedule" => {
            let id = if kind == "snippet" {
                owner_settings::SettingId::Snippet
            } else {
                owner_settings::SettingId::Schedule
            };
            let evidence = owner_settings::setting_evidence(
                context,
                caller,
                role,
                id,
                (kind == "snippet").then_some(resource_id).flatten(),
                (kind == "schedule").then_some(resource_id).flatten(),
                conn,
            )
            .await
            .map_err(|_| settings_evidence::refresh_error())?;
            Ok(evidence.access_fingerprint)
        }
        kind if kind.starts_with("setting:") => {
            let raw = kind.trim_start_matches("setting:");
            let Some(id) = owner_settings::SettingId::parse(raw) else {
                return Err(settings_evidence::refresh_error());
            };
            let evidence =
                owner_settings::setting_evidence(context, caller, role, id, None, None, conn)
                    .await
                    .map_err(|_| settings_evidence::refresh_error())?;
            Ok(evidence.access_fingerprint)
        }
        "go_native_pair" => Ok(go_pair::access_fingerprint(caller.owner_id)),
        "go_permissions" => Ok(go_permissions::access_fingerprint(caller.owner_id)),
        "go_registration" => Ok(go_registration::access_fingerprint(caller.owner_id)),
        "go_legacy_conversion" => Ok(go_legacy_conversion::access_fingerprint(caller.owner_id)),
        "routing" => Ok(settings_evidence::access_hash(
            json!({"owner": caller.owner_id, "setting": "routing"}),
        )),
        "whitelist" => Ok(settings_evidence::access_hash(
            json!({"owner": caller.owner_id, "setting": "whitelist"}),
        )),
        "preset" => {
            let Some(preset_id) = resource_id else {
                return Err(settings_evidence::refresh_error());
            };
            let exists: bool = sqlx::query_scalar(
                "select exists(select 1 from instruction_presets
                  where owner_id=$1 and id=$2 and purpose='instructions' and deleted_at is null)",
            )
            .bind(caller.owner_id)
            .bind(preset_id)
            .fetch_one(&mut *conn)
            .await?;
            if !exists {
                return Err(settings_evidence::refresh_error());
            }
            Ok(settings_evidence::access_hash(json!({
                "owner": caller.owner_id,
                "preset": preset_id,
                "purpose": "instructions",
            })))
        }
        "opencode" => {
            let Some(machine_id) = resource_id else {
                return Err(settings_evidence::refresh_error());
            };
            let exists: bool = sqlx::query_scalar(
                "select exists(select 1 from machines where id=$1 and owner_id=$2)",
            )
            .bind(machine_id)
            .bind(caller.owner_id)
            .fetch_one(&mut *conn)
            .await?;
            if !exists {
                return Err(settings_evidence::refresh_error());
            }
            Ok(settings_evidence::access_hash(
                json!({"owner": caller.owner_id, "machine": machine_id}),
            ))
        }
        _ => Err(settings_evidence::refresh_error()),
    }
}

#[derive(Clone, Copy)]
enum Revalidation {
    Fresh,
    ScheduleDependenciesChanged,
    Stale,
}

/// Общие параметры проверки привязки настройки, уже собранные вызывающим.
#[derive(Clone, Copy)]
pub(crate) struct BindingRuntime<'a> {
    limits: &'a crate::config::LimitsConfig,
    cloud_configured: bool,
    config: &'a SessionToolsConfig,
}

impl<'a> BindingRuntime<'a> {
    pub(crate) fn new(
        limits: &'a crate::config::LimitsConfig,
        cloud_configured: bool,
        config: &'a SessionToolsConfig,
    ) -> Self {
        Self {
            limits,
            cloud_configured,
            config,
        }
    }
}

async fn revalidate_live_binding(
    context: &ToolContext,
    caller: &Caller,
    role: &owner_settings::RoleProjection,
    conn: &mut PgConnection,
    expected: &EvidenceBinding,
    native_pair: go_pair::NativePairRuntime<'_>,
) -> Result<(), ToolError> {
    let runtime = BindingRuntime::new(&context.limits, context.cloud.is_some(), &context.config);
    match revalidate_live_binding_live(conn, caller, role, expected, runtime, native_pair).await? {
        Revalidation::Fresh => Ok(()),
        Revalidation::ScheduleDependenciesChanged | Revalidation::Stale => {
            Err(settings_evidence::refresh_error())
        }
    }
}

async fn revalidate_live_binding_live(
    conn: &mut PgConnection,
    caller: &Caller,
    role: &owner_settings::RoleProjection,
    expected: &EvidenceBinding,
    runtime: BindingRuntime<'_>,
    native_pair: go_pair::NativePairRuntime<'_>,
) -> Result<Revalidation, sqlx::Error> {
    let BindingRuntime {
        limits,
        cloud_configured,
        config,
    } = runtime;
    let stale = || Ok(Revalidation::Stale);
    let live = match expected.kind.as_str() {
        "go_native_pair" => {
            if go_pair::revalidate(conn, caller, role, expected, native_pair, limits).await? {
                return Ok(Revalidation::Fresh);
            }
            return stale();
        }
        "go_permissions" => {
            if go_permissions::revalidate(conn, caller, role, expected, limits).await? {
                return Ok(Revalidation::Fresh);
            }
            return stale();
        }
        "go_registration" => {
            if go_registration::revalidate(conn, caller, role, expected, native_pair, limits)
                .await?
            {
                return Ok(Revalidation::Fresh);
            }
            return stale();
        }
        "go_legacy_conversion" => {
            if go_legacy_conversion::revalidate(conn, caller, role, expected, native_pair, limits)
                .await?
            {
                return Ok(Revalidation::Fresh);
            }
            return stale();
        }
        "snippet" | "schedule" => {
            let id = if expected.kind == "snippet" {
                owner_settings::SettingId::Snippet
            } else {
                owner_settings::SettingId::Schedule
            };
            let evidence = match owner_settings::setting_evidence_live(
                conn,
                caller,
                role,
                owner_settings::SettingTarget {
                    id,
                    snippet: (expected.kind == "snippet")
                        .then_some(expected.resource_id)
                        .flatten(),
                    schedule: (expected.kind == "schedule")
                        .then_some(expected.resource_id)
                        .flatten(),
                },
                limits,
                cloud_configured,
                config,
            )
            .await
            {
                Ok(evidence) => evidence,
                Err(error) if error.code == ToolErrorCode::Internal => {
                    return Err(sqlx::Error::Protocol(error.message));
                }
                Err(_) => return stale(),
            };
            let mut binding = owner_settings::setting_evidence_binding(
                id,
                (expected.kind == "snippet")
                    .then_some(expected.resource_id)
                    .flatten(),
                (expected.kind == "schedule")
                    .then_some(expected.resource_id)
                    .flatten(),
                &evidence,
            );
            if expected.kind == "schedule" {
                let mut keys = settings_evidence::dependency_keys(&binding.basis);
                for key in settings_evidence::dependency_keys(&expected.basis) {
                    if !keys.contains(&key) {
                        keys.push(key);
                    }
                }
                settings_evidence::attach_dependencies(conn, &mut binding.basis, &keys).await?;
            }
            binding
        }
        kind if kind.starts_with("setting:") => {
            let raw = kind.trim_start_matches("setting:");
            let Some(id) = owner_settings::SettingId::parse(raw) else {
                return stale();
            };
            let evidence = match owner_settings::setting_evidence_live(
                conn,
                caller,
                role,
                owner_settings::SettingTarget {
                    id,
                    snippet: None,
                    schedule: None,
                },
                limits,
                cloud_configured,
                config,
            )
            .await
            {
                Ok(evidence) => evidence,
                Err(error) if error.code == ToolErrorCode::Internal => {
                    return Err(sqlx::Error::Protocol(error.message));
                }
                Err(_) => return stale(),
            };
            owner_settings::setting_evidence_binding(id, None, None, &evidence)
        }
        "routing" => {
            let snapshot = routing_snapshot(conn, caller.owner_id, caller.conversation_id).await?;
            EvidenceBinding {
                kind: "routing".to_owned(),
                resource_id: None,
                projection_hash: snapshot.projection_hash,
                visible_revision: snapshot.revision,
                basis: snapshot.basis,
                access_fingerprint: snapshot.access_fingerprint,
            }
        }
        "whitelist" => {
            let snapshot =
                whitelist_snapshot(conn, caller.owner_id, caller.conversation_id).await?;
            EvidenceBinding {
                kind: "whitelist".to_owned(),
                resource_id: None,
                projection_hash: snapshot.projection_hash,
                visible_revision: snapshot.revision,
                basis: snapshot.basis,
                access_fingerprint: snapshot.access_fingerprint,
            }
        }
        "preset" => {
            let Some(preset_id) = expected.resource_id else {
                return stale();
            };
            let reference = PresetRef::Custom(preset_id);
            let preset = match presets::get_for(
                conn,
                caller.owner_id,
                &reference,
                PresetPurpose::Instructions,
            )
            .await
            {
                Ok(preset) => preset,
                Err(presets::PresetError::Db(error)) => return Err(error),
                Err(_) => return stale(),
            };
            let text = preset.text.unwrap_or_default();
            let revision = preset.summary.revision.unwrap_or(1);
            preset_evidence_binding(
                conn,
                caller.owner_id,
                caller.conversation_id,
                preset_id,
                &preset.summary.title,
                &text,
                revision,
            )
            .await?
        }
        "opencode" => {
            let Some(machine_id) = expected.resource_id else {
                return stale();
            };
            let name: Option<String> =
                sqlx::query_scalar("select name from machines where id=$1 and owner_id=$2")
                    .bind(machine_id)
                    .bind(caller.owner_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            let Some(name) = name else {
                return stale();
            };
            let raw_setting = opencode_catalog::load(conn, machine_id).await?;
            let raw_value = serde_json::to_value(&raw_setting).unwrap_or(Value::Null);
            let (projected, hidden) = project_opencode_setting(raw_setting.as_ref());
            let revision = opencode_catalog::revision(projected.as_ref());
            let dependencies_match =
                settings_evidence::dependencies_live_match(conn, &expected.basis).await?;
            if expected.basis["raw_setting"] != raw_value
                || expected.basis["machine_name"] != json!(name)
                || expected.basis["raw_setting_incomplete"] != json!(hidden)
                || revision != expected.visible_revision
                || !dependencies_match
            {
                return stale();
            }
            expected.clone()
        }
        _ => return stale(),
    };
    if live.kind != expected.kind
        || live.resource_id != expected.resource_id
        || live.projection_hash != expected.projection_hash
        || live.visible_revision != expected.visible_revision
        || live.access_fingerprint != expected.access_fingerprint
    {
        return stale();
    }
    if live.basis_hash() == expected.basis_hash() {
        return Ok(Revalidation::Fresh);
    }
    if expected.kind == "schedule"
        && settings_evidence::without_dependencies(&live.basis)
            == settings_evidence::without_dependencies(&expected.basis)
    {
        return Ok(Revalidation::ScheduleDependenciesChanged);
    }
    stale()
}

/// Создать карточку, событие в ленте, push владельцу и задание на суточный срок.
async fn open_proposal(
    context: &ToolContext,
    caller: &Caller,
    proposal: SettingsProposal,
    basis: ProposalBasis,
    native_pair: go_pair::NativePairRuntime<'_>,
) -> Result<Value, ToolError> {
    let mut tx = crate::db::begin(&context.pool).await?;
    send::lock_queue(&mut tx, caller.conversation_id).await?;
    let generation: Option<i64> = sqlx::query_scalar(
        "select generation from executions
          where id=$1 and conversation_id=$2 and state not in ('stopped','failed','owner_lost')",
    )
    .bind(caller.execution_id)
    .bind(caller.conversation_id)
    .fetch_optional(&mut *tx)
    .await?;
    if generation.is_none() {
        return Err(ToolError::new(ToolErrorCode::ConversationClosed));
    }
    let live_role = owner_settings::current_role(&mut tx, caller).await?;
    if !live_role.can_propose {
        return Err(ToolError::with_message(
            ToolErrorCode::ReadOnlySession,
            "this session cannot propose settings changes",
        ));
    }
    if live_role.rights_fingerprint(caller.owner_id, caller.conversation_id)
        != basis.role_fingerprint
    {
        return Err(settings_evidence::refresh_error());
    }
    if let Some(existing) = settings_evidence::load_operation(
        &mut tx,
        caller.owner_id,
        caller.conversation_id,
        &basis.operation_key,
    )
    .await?
    {
        if existing.intent_hash != basis.intent_hash {
            return Err(invalid(
                "operation_key_conflict: this operation_key was already used for a different settings intent",
            ));
        }
        if existing.role_fingerprint != basis.role_fingerprint {
            return Err(settings_evidence::refresh_error());
        }
        let access = live_access_fingerprint(
            context,
            caller,
            &live_role,
            &existing.setting_kind,
            existing.resource_id,
            &mut tx,
        )
        .await?;
        if access != existing.access_fingerprint {
            return Err(settings_evidence::refresh_error());
        }
        let state = settings_evidence::request_state(&mut tx, existing.request_id)
            .await?
            .ok_or_else(settings_evidence::refresh_error)?;
        tx.commit().await?;
        return Ok(operation_answer(existing.request_id, &state));
    }
    revalidate_live_binding(
        context,
        caller,
        &live_role,
        &mut tx,
        &basis.binding,
        native_pair,
    )
    .await?;
    let id = Uuid::now_v7();
    let deadline: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp() + $1::interval")
        .bind(format!("{} seconds", EXPIRY.num_seconds()))
        .fetch_one(&mut *tx)
        .await?;
    let payload =
        serde_json::to_value(&proposal).map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
    // Каждая карточка — запрос, суточное задание и пуш владельцу на телефон. Агент, который
    // зациклился и слегка меняет значение, не должен заводить их без счёта: по одной открытой
    // карточке на настройку и разговор и общий часовой предел, как у карточек запуска.
    // Очередь разговора уже под замком, поэтому два вызова проверку вместе не пройдут.
    let (recent, open): (i64, Option<Uuid>) = sqlx::query_as(
        "select count(*) filter (where created_at > clock_timestamp() - $2::interval),
                (array_agg(id) filter (where state in ('open','decision_saved')
                    and request_payload->>'setting' = $3
                    and coalesce(request_payload->>'preset_id',
                                 request_payload->>'snippet_id',
                                 request_payload->>'schedule_id',
                                 request_payload->>'machine_id') is not distinct from $4))[1]
           from requests where conversation_id=$1 and kind='settings_change'",
    )
    .bind(caller.conversation_id)
    .bind(format!("{} seconds", PROPOSAL_WINDOW.num_seconds()))
    .bind(payload["setting"].as_str())
    .bind(
        payload["preset_id"]
            .as_str()
            .or_else(|| payload["snippet_id"].as_str())
            .or_else(|| payload["schedule_id"].as_str())
            .or_else(|| payload["machine_id"].as_str()),
    )
    .fetch_one(&mut *tx)
    .await?;
    if let Some(open) = open {
        return Err(ToolError::with_message(
            ToolErrorCode::RateLimited,
            format!(
                "a proposal for this setting is already waiting for the owner (request {open}); \
                 wait for the outcome message"
            ),
        ));
    }
    if recent >= PROPOSALS_PER_WINDOW {
        return Err(ToolError::with_message(
            ToolErrorCode::RateLimited,
            format!("{recent} settings proposals in the last hour; try again later"),
        ));
    }
    requests::create_request_in_tx(
        &mut tx,
        &requests::NewRequest {
            id,
            conversation_id: caller.conversation_id,
            execution_id: caller.execution_id,
            generation: generation.unwrap_or_default(),
            kind: RequestKind::SettingsChange,
            native_request_id: format!("settings:{}", id),
            request_payload: payload.clone(),
            expires_at: Some(deadline),
        },
    )
    .await?;
    settings_evidence::save_proposal_basis(
        &mut tx,
        id,
        caller,
        &basis.role_fingerprint,
        &basis.binding,
        basis.proof_token.as_deref(),
    )
    .await?;
    settings_evidence::save_operation(
        &mut tx,
        id,
        caller,
        &basis.operation_key,
        &basis.intent_hash,
        &basis.role_fingerprint,
        &basis.binding,
    )
    .await?;
    if let SettingsProposal::Schedule(change) = &proposal {
        crate::go_policy::pin_schedule_request_permissions_in_tx(
            &mut tx,
            caller.owner_id,
            id,
            &change.after,
        )
        .await?;
        let value: crate::schedules::agent::ScheduleValue =
            serde_json::from_value(change.after.clone())
                .map_err(|_| invalid("invalid schedule"))?;
        let intent = value.create_go_intent().map_err(schedule_tool_error)?;
        if intent == crate::schedules::ScheduleGoIntent::NativeAuto && !context.routing_enabled {
            return Err(invalid("routing disabled"));
        }
        if let Some(choice) = crate::go_native_approval::schedule::select(
            &mut tx,
            Some(&context.registry),
            caller.owner_id,
            &value.target,
            &intent,
            true,
        )
        .await
        .map_err(schedule_tool_error)?
        {
            // Карточка «Авто → Авто» не показывает замену профилей или
            // разрешений. Такую замену владелец подтверждает в редакторе.
            if intent == crate::schedules::ScheduleGoIntent::NativeAuto
                && let Some(schedule) = change.schedule_id
                && change.before["go_intent"]["kind"] == "native_auto"
                && crate::go_native_approval::schedule::saved(&mut tx, caller.owner_id, schedule)
                    .await?
                    .as_ref()
                    != Some(&choice)
            {
                return Err(invalid(
                    "schedule: native_go_choice_changed; the owner must reselect native Auto in the schedule editor",
                ));
            }
            sqlx::query(
                "insert into go_request_permission_pins(request_id,owner_id,go_native_choice)
                 values ($1,$2,$3) on conflict(request_id) do update set go_native_choice=excluded.go_native_choice",
            )
            .bind(id)
            .bind(caller.owner_id)
            .bind(choice)
            .execute(&mut *tx)
            .await?;
        }
    }
    let event = events::append(
        &mut tx,
        NewEvent {
            scope: Scope::Conversation {
                id: caller.conversation_id,
            },
            kind: "request_opened",
            conversation_id: Some(caller.conversation_id),
            execution_id: Some(caller.execution_id),
            payload: json!({
                "request_id": id,
                "kind": RequestKind::SettingsChange.as_str(),
                "payload": payload,
            }),
            correlation_id: caller.call_id,
        },
    )
    .await?;
    sqlx::query("update requests set created_seq=$2 where id=$1")
        .bind(id)
        .bind(event.scope_seq)
        .execute(&mut *tx)
        .await?;
    crate::notify::on_request_opened_in_tx(&mut tx, caller.conversation_id, id).await?;
    subs::insert_job(
        &mut tx,
        caller.owner_id,
        caller.conversation_id,
        deadline,
        &json!({"action": "settings_expire", "request_id": id}),
    )
    .await?;
    tx.commit().await?;
    Ok(pending(id))
}

const MAX_PAGE_BYTES: usize = owner_settings::MAX_SETTINGS_PAGE_BYTES;
const MAX_CALL_BYTES: usize = canterlot_proto::limits::MAX_AGENT_CALL_BYTES;

fn proposal_bytes(id: &str, after: &Value, base_revision: i64) -> usize {
    serde_json::to_vec(&json!({
        "setting": id,
        "after": after,
        "reason": "",
        "base_revision": base_revision,
    }))
    .map_or(usize::MAX, |bytes| bytes.len())
}

fn ensure_can_propose(role: &owner_settings::RoleProjection) -> Result<(), ToolError> {
    if role.can_propose {
        Ok(())
    } else {
        Err(ToolError::with_message(
            ToolErrorCode::ReadOnlySession,
            "this session cannot propose settings changes",
        ))
    }
}

struct RoutingSnapshot {
    policy: Option<routing::Policy>,
    revision: i64,
    basis: Value,
    projection_hash: String,
    access_fingerprint: String,
    response: Value,
    fits: bool,
}

async fn routing_snapshot(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation_id: Uuid,
) -> Result<RoutingSnapshot, sqlx::Error> {
    let row: Option<(Option<Value>, i64)> =
        sqlx::query_as("select routing_policy,routing_policy_revision from owners where id=$1")
            .bind(owner)
            .fetch_optional(&mut *conn)
            .await?;
    let (stored, revision) = row.unwrap_or((None, 0));
    let policy = stored
        .as_ref()
        .map(|value| serde_json::from_value::<routing::Policy>(value.clone()).unwrap_or_default());
    let response = json!({
        "policy": &policy,
        "revision": revision,
        "builtin": routing::builtin(),
    });
    let mut basis = json!({"raw_stored": stored, "revision": revision});
    let keys = vec![
        owner_settings::role_dependency_key(conversation_id),
        format!("value:routing:{owner}"),
    ];
    settings_evidence::attach_dependencies(&mut *conn, &mut basis, &keys).await?;
    let projection_hash = settings_evidence::hash_json(&response);
    let access_fingerprint =
        settings_evidence::access_hash(json!({"owner": owner, "setting": "routing"}));
    let fits = serde_json::to_vec(&response).is_ok_and(|bytes| bytes.len() + 128 <= MAX_PAGE_BYTES);
    Ok(RoutingSnapshot {
        policy,
        revision,
        basis,
        projection_hash,
        access_fingerprint,
        response,
        fits,
    })
}

struct WhitelistSnapshot {
    entries: Vec<whitelist::WhitelistEntry>,
    is_default: bool,
    revision: i64,
    basis: Value,
    projection_hash: String,
    access_fingerprint: String,
    response: Value,
    fits: bool,
}

async fn whitelist_snapshot(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation_id: Uuid,
) -> Result<WhitelistSnapshot, sqlx::Error> {
    let (view, revision) = whitelist::view_with_revision(&mut *conn, owner).await?;
    let response = json!({
        "entries": &view.entries,
        "is_default": view.is_default,
        "default_entries": &view.default_entries,
        "revision": revision,
    });
    let mut basis = json!({"view": &view, "revision": revision});
    let keys = vec![
        owner_settings::role_dependency_key(conversation_id),
        format!("value:whitelist:{owner}"),
    ];
    settings_evidence::attach_dependencies(&mut *conn, &mut basis, &keys).await?;
    let projection_hash = settings_evidence::hash_json(&response);
    let access_fingerprint =
        settings_evidence::access_hash(json!({"owner": owner, "setting": "whitelist"}));
    let fits = serde_json::to_vec(&response).is_ok_and(|bytes| bytes.len() + 128 <= MAX_PAGE_BYTES);
    Ok(WhitelistSnapshot {
        entries: view.entries,
        is_default: view.is_default,
        revision,
        basis,
        projection_hash,
        access_fingerprint,
        response,
        fits,
    })
}

pub(crate) fn preset_legacy_read_safe(preset: &crate::presets::Preset) -> bool {
    serde_json::to_vec(preset).is_ok_and(|bytes| {
        bytes.len() <= owner_settings::MAX_SETTINGS_PAGE_BYTES.saturating_sub(4096)
    })
}

pub(crate) async fn preset_evidence_binding(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation_id: Uuid,
    preset_id: Uuid,
    title: &str,
    text: &str,
    revision: i64,
) -> Result<EvidenceBinding, sqlx::Error> {
    let mut basis = json!({
        "id": preset_id,
        "title": title,
        "text": text,
        "revision": revision,
        "purpose": "instructions",
    });
    let keys = vec![
        owner_settings::role_dependency_key(conversation_id),
        format!("value:preset:{preset_id}"),
    ];
    settings_evidence::attach_dependencies(&mut *conn, &mut basis, &keys).await?;
    let projection = json!({
        "id": preset_id,
        "title": title,
        "text": text,
        "revision": revision,
    });
    Ok(EvidenceBinding {
        kind: "preset".to_owned(),
        resource_id: Some(preset_id),
        projection_hash: settings_evidence::hash_json(&projection),
        visible_revision: revision,
        basis,
        access_fingerprint: settings_evidence::access_hash(
            json!({"owner": owner, "preset": preset_id, "purpose": "instructions"}),
        ),
    })
}

fn too_large_routing(snapshot: &RoutingSnapshot, bytes: usize) -> Value {
    json!({
        "policy": Value::Null,
        "revision": snapshot.revision,
        "builtin": routing::builtin(),
        "value_complete": false,
        "read_proof": Value::Null,
        "too_large": {
            "serialized_bytes": bytes,
            "page_limit_bytes": MAX_PAGE_BYTES,
        },
        "manual_path": "/settings?c=routing",
        "manual_edit": {
            "path": "/settings?c=routing",
            "reason": "value_too_large",
            "limit_bytes": MAX_PAGE_BYTES,
        },
    })
}

fn too_large_whitelist(snapshot: &WhitelistSnapshot, bytes: usize) -> Value {
    json!({
        "entries": Value::Null,
        "is_default": snapshot.is_default,
        "default_entries": Value::Null,
        "revision": snapshot.revision,
        "value_complete": false,
        "read_proof": Value::Null,
        "too_large": {
            "serialized_bytes": bytes,
            "page_limit_bytes": MAX_PAGE_BYTES,
        },
        "manual_path": "/settings?c=delegation",
        "manual_edit": {
            "path": "/settings?c=delegation",
            "reason": "value_too_large",
            "limit_bytes": MAX_PAGE_BYTES,
        },
    })
}

/// Текущая политика владельца и её ревизия — тот же чтение, что у экрана настроек.
pub async fn routing_policy(
    context: &ToolContext,
    caller: &Caller,
    _arguments: Value,
) -> Result<Value, ToolError> {
    let mut conn = context.pool.acquire().await?;
    let role = owner_settings::current_role(&mut conn, caller).await?;
    let snapshot = routing_snapshot(&mut conn, caller.owner_id, caller.conversation_id).await?;
    let bytes = serde_json::to_vec(&snapshot.response).map_or(usize::MAX, |bytes| bytes.len());
    if !snapshot.fits || bytes + 128 > MAX_PAGE_BYTES {
        settings_evidence::mark_read_incomplete(&mut conn, caller, "routing", None).await?;
        return Ok(too_large_routing(&snapshot, bytes));
    }
    let mut answer = snapshot.response.clone();
    answer["value_complete"] = json!(true);
    let binding = EvidenceBinding {
        kind: "routing".to_owned(),
        resource_id: None,
        projection_hash: snapshot.projection_hash.clone(),
        visible_revision: snapshot.revision,
        basis: snapshot.basis.clone(),
        access_fingerprint: snapshot.access_fingerprint.clone(),
    };
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let token =
        settings_evidence::issue_read_proof(&mut conn, caller, &role_fingerprint, &binding).await?;
    answer["read_proof"] = json!(token);
    Ok(answer)
}

/// Текущий список делегирования и его ревизия — тот же чтение, что у экрана настроек.
pub async fn whitelist(
    context: &ToolContext,
    caller: &Caller,
    _arguments: Value,
) -> Result<Value, ToolError> {
    let mut conn = context.pool.acquire().await?;
    let role = owner_settings::current_role(&mut conn, caller).await?;
    let snapshot = whitelist_snapshot(&mut conn, caller.owner_id, caller.conversation_id).await?;
    let bytes = serde_json::to_vec(&snapshot.response).map_or(usize::MAX, |bytes| bytes.len());
    if !snapshot.fits || bytes + 128 > MAX_PAGE_BYTES {
        settings_evidence::mark_read_incomplete(&mut conn, caller, "whitelist", None).await?;
        return Ok(too_large_whitelist(&snapshot, bytes));
    }
    let mut answer = snapshot.response.clone();
    answer["value_complete"] = json!(true);
    let binding = EvidenceBinding {
        kind: "whitelist".to_owned(),
        resource_id: None,
        projection_hash: snapshot.projection_hash.clone(),
        visible_revision: snapshot.revision,
        basis: snapshot.basis.clone(),
        access_fingerprint: snapshot.access_fingerprint.clone(),
    };
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let token =
        settings_evidence::issue_read_proof(&mut conn, caller, &role_fingerprint, &binding).await?;
    answer["read_proof"] = json!(token);
    Ok(answer)
}

pub async fn propose_routing(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: RoutingArgs = super::parse_arguments("settings.propose_routing", arguments)?;
    if let Some(policy) = args.policy.as_ref()
        && let Err(message) = routing::validate(policy)
    {
        return Err(invalid(format!("routing_policy_invalid: {message}")));
    }
    let mut conn = context.pool.acquire().await?;
    let role = owner_settings::current_role(&mut conn, caller).await?;
    let snapshot = routing_snapshot(&mut conn, caller.owner_id, caller.conversation_id).await?;
    let binding = EvidenceBinding {
        kind: "routing".to_owned(),
        resource_id: None,
        projection_hash: snapshot.projection_hash.clone(),
        visible_revision: snapshot.revision,
        basis: snapshot.basis.clone(),
        access_fingerprint: snapshot.access_fingerprint.clone(),
    };
    let op_key = operation_key(args.operation_key.as_deref(), caller)?;
    let intent = intent_hash(
        "routing",
        json!({"setting": "routing"}),
        &serde_json::to_value(&args.policy).unwrap_or(Value::Null),
        &args.reason,
    );
    if let Some(answer) = replay_operation(
        &mut conn,
        caller,
        &role,
        &op_key,
        &intent,
        &binding.access_fingerprint,
    )
    .await?
    {
        return Ok(answer);
    }
    let legacy_safe = snapshot.fits
        && serde_json::to_vec(&json!({
            "policy": &args.policy,
            "reason": &args.reason,
            "base_revision": args.base_revision,
        }))
        .is_ok_and(|bytes| bytes.len() <= MAX_CALL_BYTES.saturating_sub(256));
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let proof_token = settings_evidence::authorize_replacement(
        &mut conn,
        caller,
        &role_fingerprint,
        &args.read_proof,
        &binding,
        legacy_safe,
    )
    .await?;
    ensure_can_propose(&role)?;
    if args.base_revision != snapshot.revision {
        return Err(invalid(
            "the routing policy changed; read settings.routing again",
        ));
    }
    if args.policy == snapshot.policy {
        return Err(identical());
    }
    drop(conn);
    open_proposal(
        context,
        caller,
        SettingsProposal::Routing {
            before: snapshot.policy,
            after: args.policy,
            reason: args.reason,
            base_revision: args.base_revision,
        },
        ProposalBasis {
            binding,
            role_fingerprint,
            proof_token,
            operation_key: op_key,
            intent_hash: intent,
        },
        go_pair::NativePairRuntime::unavailable(),
    )
    .await
}

pub async fn propose_whitelist(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: WhitelistArgs = super::parse_arguments("settings.propose_whitelist", arguments)?;
    if args
        .entries
        .as_deref()
        .is_some_and(|entries| !whitelist::valid(entries))
    {
        return Err(invalid("spawn_whitelist_invalid: invalid entries"));
    }
    let mut conn = context.pool.acquire().await?;
    let role = owner_settings::current_role(&mut conn, caller).await?;
    let snapshot = whitelist_snapshot(&mut conn, caller.owner_id, caller.conversation_id).await?;
    let binding = EvidenceBinding {
        kind: "whitelist".to_owned(),
        resource_id: None,
        projection_hash: snapshot.projection_hash.clone(),
        visible_revision: snapshot.revision,
        basis: snapshot.basis.clone(),
        access_fingerprint: snapshot.access_fingerprint.clone(),
    };
    let op_key = operation_key(args.operation_key.as_deref(), caller)?;
    let intent = intent_hash(
        "whitelist",
        json!({"setting": "whitelist"}),
        &serde_json::to_value(&args.entries).unwrap_or(Value::Null),
        &args.reason,
    );
    if let Some(answer) = replay_operation(
        &mut conn,
        caller,
        &role,
        &op_key,
        &intent,
        &binding.access_fingerprint,
    )
    .await?
    {
        return Ok(answer);
    }
    let legacy_safe = snapshot.fits
        && serde_json::to_vec(&json!({
            "entries": &args.entries,
            "reason": &args.reason,
            "base_revision": args.base_revision,
        }))
        .is_ok_and(|bytes| bytes.len() <= MAX_CALL_BYTES.saturating_sub(256));
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let proof_token = settings_evidence::authorize_replacement(
        &mut conn,
        caller,
        &role_fingerprint,
        &args.read_proof,
        &binding,
        legacy_safe,
    )
    .await?;
    ensure_can_propose(&role)?;
    if args.base_revision != snapshot.revision {
        return Err(invalid(
            "the spawn whitelist changed; read settings.whitelist again",
        ));
    }
    let before = (!snapshot.is_default).then_some(snapshot.entries);
    if args.entries == before {
        return Err(identical());
    }
    drop(conn);
    open_proposal(
        context,
        caller,
        SettingsProposal::Whitelist {
            before,
            after: args.entries,
            reason: args.reason,
            base_revision: args.base_revision,
        },
        ProposalBasis {
            binding,
            role_fingerprint,
            proof_token,
            operation_key: op_key,
            intent_hash: intent,
        },
        go_pair::NativePairRuntime::unavailable(),
    )
    .await
}

pub async fn propose_preset(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: PresetArgs = super::parse_arguments("settings.propose_preset", arguments)?;
    let reference = PresetRef::parse(&args.id).map_err(|_| invalid("preset_not_found"))?;
    let PresetRef::Custom(id) = reference else {
        return Err(invalid("a builtin preset cannot be changed"));
    };
    presets::validate_text(&args.text, PresetPurpose::Instructions)
        .map_err(|error| invalid(format!("preset_invalid: {error}")))?;
    // Пресет читают сессии обоих доменов: текст от агента проходит детектор секретов памяти
    // ещё до карточки, чтобы пароль не ушёл владельцу в пуше и не лёг в запрос.
    if crate::memory::secrets::scan(&args.text).is_some() {
        return Err(invalid(format!(
            "preset_invalid: {}; ask the owner for secrets with secret_request",
            presets::FIELD_LOOKS_LIKE_SECRET
        )));
    }
    let replacement_bytes = serde_json::to_vec(&json!({
        "id": &args.id,
        "text": &args.text,
        "reason": &args.reason,
        "base_revision": args.base_revision,
    }))
    .map_or(usize::MAX, |bytes| bytes.len());
    if replacement_bytes > MAX_CALL_BYTES.saturating_sub(256) {
        return Err(invalid(
            "preset_too_large: replacement arguments exceed the agent call limit; edit the preset in the app at /presets",
        ));
    }
    let mut conn = context.pool.acquire().await?;
    let role = owner_settings::current_role(&mut conn, caller).await?;
    let preset = presets::get_for(
        &mut conn,
        caller.owner_id,
        &reference,
        PresetPurpose::Instructions,
    )
    .await
    .map_err(|_| invalid("preset_not_found"))?;
    let revision = preset.summary.revision.unwrap_or(1);
    let legacy_read_safe = preset_legacy_read_safe(&preset);
    let before = preset.text.unwrap_or_default();
    let binding = preset_evidence_binding(
        &mut conn,
        caller.owner_id,
        caller.conversation_id,
        id,
        &preset.summary.title,
        &before,
        revision,
    )
    .await?;
    let op_key = operation_key(args.operation_key.as_deref(), caller)?;
    let intent = intent_hash(
        "preset",
        json!({"preset_id": id}),
        &json!(args.text),
        &args.reason,
    );
    if let Some(answer) = replay_operation(
        &mut conn,
        caller,
        &role,
        &op_key,
        &intent,
        &binding.access_fingerprint,
    )
    .await?
    {
        return Ok(answer);
    }
    let legacy_safe = legacy_read_safe && replacement_bytes <= MAX_CALL_BYTES.saturating_sub(256);
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let proof_token = settings_evidence::authorize_replacement(
        &mut conn,
        caller,
        &role_fingerprint,
        &args.read_proof,
        &binding,
        legacy_safe,
    )
    .await?;
    ensure_can_propose(&role)?;
    if args.base_revision != revision {
        return Err(invalid(
            "the preset changed; read canterlot_presets_list again",
        ));
    }
    if args.text == before {
        return Err(identical());
    }
    drop(conn);
    open_proposal(
        context,
        caller,
        SettingsProposal::Preset {
            preset_id: id,
            title: preset.summary.title,
            before,
            after: args.text,
            reason: args.reason,
            base_revision: args.base_revision,
        },
        ProposalBasis {
            binding,
            role_fingerprint,
            proof_token,
            operation_key: op_key,
            intent_hash: intent,
        },
        go_pair::NativePairRuntime::unavailable(),
    )
    .await
}

/// Сколько ждать воркер: инструмент агента не должен висеть из-за молчащей машины.
const OPENCODE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenCodeReadArgs {
    machine_id: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

/// `null` — сброс к worker.toml; пропущенное поле не сбрасывает молча.
fn required_setting<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<OpenCodeSetting>, D::Error> {
    Option::deserialize(deserializer)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenCodeProposeArgs {
    machine_id: Option<String>,
    #[serde(deserialize_with = "required_setting")]
    setting: Option<OpenCodeSetting>,
    reason: String,
    base_revision: i64,
    #[serde(
        default,
        deserialize_with = "settings_evidence::deserialize_read_proof"
    )]
    read_proof: ProofArg,
    operation_key: Option<String>,
}

struct OpenCodeMachine {
    id: Uuid,
    name: String,
    setting: Option<OpenCodeSetting>,
}

/// Машина владельца и её настройка; без `machine_id` — машина самой сессии.
async fn opencode_machine(
    context: &ToolContext,
    caller: &Caller,
    machine_id: Option<&str>,
) -> Result<OpenCodeMachine, ToolError> {
    let id = match machine_id {
        Some(raw) => Uuid::parse_str(raw).map_err(|_| invalid("machine_id must be a UUID"))?,
        None => caller.machine_id,
    };
    let mut conn = context.pool.acquire().await?;
    let name: Option<String> =
        sqlx::query_scalar("select name from machines where id=$1 and owner_id=$2")
            .bind(id)
            .bind(caller.owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    let name = name.ok_or_else(|| invalid("machine_not_found"))?;
    let setting = opencode_catalog::load(&mut conn, id).await?;
    Ok(OpenCodeMachine { id, name, setting })
}

/// Каталог машины при таком значении настройки; `None` — по worker.toml.
async fn opencode_preview(
    context: &ToolContext,
    machine: Uuid,
    setting: Option<&OpenCodeSetting>,
) -> Result<canterlot_proto::worker::v1::OpenCodeCatalogOverview, crate::session::OwnerReadError> {
    context
        .registry
        .machine_opencode_catalog(
            machine,
            setting.map(OpenCodeSetting::to_message),
            setting.is_none(),
            OPENCODE_WAIT,
        )
        .await
}

fn opencode_json_char_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
        ch if (ch as u32) < 0x20 => 6,
        ch => ch.len_utf8(),
    }
}

fn opencode_partial(
    original: &OpenCodeSetting,
    provider_ids: &[String],
    patterns: &[(String, String)],
) -> Value {
    let mut provider_models: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for (provider, pattern) in patterns {
        provider_models
            .entry(provider.clone())
            .or_default()
            .push(pattern.clone());
    }
    json!({
        "providers": provider_ids,
        "provider_models": provider_models,
        "only_free": original.only_free,
        "default_model": original.default_model.clone(),
    })
}

fn project_opencode_setting(raw: Option<&OpenCodeSetting>) -> (Option<OpenCodeSetting>, bool) {
    let Some(raw) = raw else {
        return (None, false);
    };
    let mut incomplete = false;
    let mut providers = Vec::new();
    for id in &raw.providers {
        if owner_settings::text_is_scanner_hidden(id) {
            incomplete = true;
        } else {
            providers.push(id.clone());
        }
    }
    let mut provider_models = std::collections::BTreeMap::new();
    for (provider, patterns) in &raw.provider_models {
        if owner_settings::text_is_scanner_hidden(provider) {
            incomplete = true;
            continue;
        }
        let mut kept = Vec::new();
        for pattern in patterns {
            if owner_settings::text_is_scanner_hidden(pattern) {
                incomplete = true;
            } else {
                kept.push(pattern.clone());
            }
        }
        if kept.is_empty() {
            incomplete = true;
        } else {
            provider_models.insert(provider.clone(), kept);
        }
    }
    let mut default_model = raw.default_model.clone();
    if let Some(model) = default_model.as_deref() {
        let provider = model.split_once('/').map(|(provider, _)| provider);
        if owner_settings::text_is_scanner_hidden(model)
            || provider.is_some_and(owner_settings::text_is_scanner_hidden)
        {
            incomplete = true;
            default_model = None;
        }
    }
    (
        Some(OpenCodeSetting {
            providers,
            provider_models,
            only_free: raw.only_free,
            default_model,
        }),
        incomplete,
    )
}

fn project_machine_display(machine_id: Uuid, name: &str) -> String {
    if owner_settings::text_is_scanner_hidden(name) {
        machine_id.to_string()
    } else {
        name.to_owned()
    }
}

struct OpenCodeProjection {
    machine_name: String,
    setting: Option<OpenCodeSetting>,
    revision: i64,
    providers: Vec<Value>,
    local: Option<OpenCodeSetting>,
    selected_models: Option<u32>,
    unavailable_reason: Option<String>,
}

fn opencode_visible_models_count(
    overview: &canterlot_proto::worker::v1::OpenCodeCatalogOverview,
) -> u32 {
    u32::try_from(
        overview
            .models
            .iter()
            .filter(|model| !owner_settings::text_is_scanner_hidden(model))
            .count(),
    )
    .unwrap_or(u32::MAX)
}

fn opencode_agent_providers(
    overview: &canterlot_proto::worker::v1::OpenCodeCatalogOverview,
) -> Vec<Value> {
    let raw = opencode_catalog::providers(overview);
    if let Some(evidence) = overview.agent_catalog.as_ref() {
        let mut counts: std::collections::BTreeMap<String, (u32, u32)> =
            std::collections::BTreeMap::new();
        for row in &evidence.models {
            if owner_settings::text_is_scanner_hidden(&row.id) {
                continue;
            }
            let Some((provider, _)) = row.id.split_once('/') else {
                continue;
            };
            if !opencode_catalog::provider_id(provider)
                || owner_settings::text_is_scanner_hidden(provider)
            {
                continue;
            }
            let entry = counts.entry(provider.to_owned()).or_default();
            entry.0 = entry.0.saturating_add(1);
            if row.free == Some(true) {
                entry.1 = entry.1.saturating_add(1);
            }
        }
        return counts
            .into_iter()
            .map(|(id, (models, free))| json!({"id": id, "models": models, "free": free}))
            .collect();
    }
    raw.into_iter()
        .filter(|provider| !owner_settings::text_is_scanner_hidden(&provider.id))
        .map(|provider| json!({"id": provider.id, "models": null, "free": null}))
        .collect()
}

fn project_opencode_observation(
    machine_id: Uuid,
    machine_name: &str,
    raw_setting: Option<&OpenCodeSetting>,
    reply: &Result<
        canterlot_proto::worker::v1::OpenCodeCatalogOverview,
        crate::session::OwnerReadError,
    >,
) -> OpenCodeProjection {
    let unavailable_reason = crate::http::opencode_catalog::unavailable_reason(reply);
    let (providers, local, selected_models) = match reply.as_ref() {
        Ok(overview) => {
            let local_raw = overview.local.as_ref().map(OpenCodeSetting::from_message);
            let (local, _) = project_opencode_setting(local_raw.as_ref());
            (
                opencode_agent_providers(overview),
                local,
                if overview.error.is_empty() {
                    Some(opencode_visible_models_count(overview))
                } else {
                    None
                },
            )
        }
        Err(_) => (Vec::new(), None, None),
    };
    let (setting, _) = project_opencode_setting(raw_setting);
    let revision = opencode_catalog::revision(setting.as_ref());
    OpenCodeProjection {
        machine_name: project_machine_display(machine_id, machine_name),
        setting,
        revision,
        providers,
        local,
        selected_models,
        unavailable_reason,
    }
}

fn opencode_proposal_bytes(
    setting: &Option<OpenCodeSetting>,
    revision: i64,
    include_machine_id: bool,
    machine_id: Uuid,
) -> usize {
    let mut args = json!({
        "setting": setting,
        "base_revision": revision,
        "reason": "",
    });
    if include_machine_id {
        args["machine_id"] = json!(machine_id.to_string());
    }
    serde_json::to_vec(&args).map_or(usize::MAX, |bytes| bytes.len())
}

fn attach_opencode_call_guidance(answer: &mut Value, editor: &str, wrapper_bytes: usize) {
    answer["manual_path"] = json!(editor);
    answer["manual_edit"] = json!({
        "path": editor,
        "reason": "agent_call_too_large",
        "call_limit_bytes": canterlot_proto::limits::MAX_AGENT_CALL_BYTES,
        "page_limit_bytes": owner_settings::MAX_SETTINGS_PAGE_BYTES,
    });
    answer["too_large"] = json!({
        "serialized_bytes": wrapper_bytes,
        "call_limit_bytes": canterlot_proto::limits::MAX_AGENT_CALL_BYTES,
        "page_limit_bytes": owner_settings::MAX_SETTINGS_PAGE_BYTES,
    });
}

fn bound_opencode_machine_name(mut answer: Value) -> Value {
    let Some(name) = answer["machine_name"].as_str().map(str::to_owned) else {
        return answer;
    };
    let mut probe = answer.clone();
    probe["machine_name"] = json!("");
    let Ok(bytes) = serde_json::to_vec(&probe) else {
        return answer;
    };
    if bytes.len() >= owner_settings::MAX_SETTINGS_PAGE_BYTES {
        answer["machine_name"] = json!("");
        return answer;
    }
    let budget = owner_settings::MAX_SETTINGS_PAGE_BYTES - bytes.len();
    let full_len: usize = name.chars().map(opencode_json_char_len).sum();
    if full_len <= budget {
        answer["machine_name"] = json!(name);
        return answer;
    }
    if budget <= 3 {
        answer["machine_name"] = json!("");
        return answer;
    }
    let avail = budget - 3;
    let mut out = String::new();
    let mut used = 0_usize;
    for ch in name.chars() {
        let size = opencode_json_char_len(ch);
        if used + size > avail {
            break;
        }
        used += size;
        out.push(ch);
    }
    out.push('…');
    answer["machine_name"] = json!(out);
    answer
}

fn opencode_manual(
    base: &Value,
    providers: &[Value],
    serialized_bytes: usize,
    machine_id: Uuid,
) -> Value {
    let mut answer = base.clone();
    answer["setting"] = Value::Null;
    answer["local"] = Value::Null;
    answer["providers"] = json!(providers);
    answer["value_complete"] = json!(false);
    answer["read_proof"] = Value::Null;
    answer["next_cursor"] = Value::Null;
    let editor = format!("/machines?machine={machine_id}");
    answer["manual_path"] = json!(editor);
    answer["manual_edit"] = json!({
        "path": editor,
        "reason": "value_too_large",
        "limit_bytes": owner_settings::MAX_SETTINGS_PAGE_BYTES,
        "call_limit_bytes": canterlot_proto::limits::MAX_AGENT_CALL_BYTES,
    });
    answer["too_large"] = json!({
        "serialized_bytes": serialized_bytes,
        "page_limit_bytes": owner_settings::MAX_SETTINGS_PAGE_BYTES,
        "call_limit_bytes": canterlot_proto::limits::MAX_AGENT_CALL_BYTES,
    });
    bound_opencode_machine_name(answer)
}

#[derive(Clone)]
enum OpenCodeUnit {
    ConfiguredProvider {
        local: bool,
        id: String,
    },
    Pattern {
        local: bool,
        provider: String,
        pattern: String,
    },
    LiveProvider(Value),
}

struct OpenCodeSnapshot {
    projected: OpenCodeProjection,
    base: Value,
    binding: EvidenceBinding,
    hidden: bool,
}

fn opencode_raw_catalog(
    reply: &Result<
        canterlot_proto::worker::v1::OpenCodeCatalogOverview,
        crate::session::OwnerReadError,
    >,
) -> Value {
    match reply {
        Ok(overview) => {
            let providers: Vec<Value> = overview
                .providers
                .iter()
                .map(|provider| {
                    json!({"id": provider.id, "models": provider.models, "free": provider.free})
                })
                .collect();
            let agent_catalog = overview.agent_catalog.as_ref().map(|catalog| {
                let models: Vec<Value> = catalog
                    .models
                    .iter()
                    .map(|model| json!({"id": model.id, "free": model.free}))
                    .collect();
                json!({"models": models})
            });
            let local = overview.local.as_ref().map(|filter| {
                serde_json::to_value(OpenCodeSetting::from_message(filter)).unwrap_or(Value::Null)
            });
            json!({
                "error": overview.error,
                "providers": providers,
                "models": overview.models,
                "local": local,
                "agent_catalog": agent_catalog,
            })
        }
        Err(_) => json!({"unavailable": true}),
    }
}

async fn opencode_snapshot(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation_id: Uuid,
    machine: &OpenCodeMachine,
    reply: &Result<
        canterlot_proto::worker::v1::OpenCodeCatalogOverview,
        crate::session::OwnerReadError,
    >,
) -> Result<OpenCodeSnapshot, sqlx::Error> {
    let projected =
        project_opencode_observation(machine.id, &machine.name, machine.setting.as_ref(), reply);
    let base = json!({
        "machine_id": machine.id,
        "machine_name": &projected.machine_name,
        "setting": &projected.setting,
        "revision": projected.revision,
        "unavailable_reason": &projected.unavailable_reason,
        "providers": &projected.providers,
        "local": &projected.local,
        "models": projected.selected_models,
    });
    let (_, hidden) = project_opencode_setting(machine.setting.as_ref());
    let raw_setting = serde_json::to_value(&machine.setting).unwrap_or(Value::Null);
    let raw_catalog = opencode_raw_catalog(reply);
    let mut basis = json!({
        "raw_setting": raw_setting,
        "raw_setting_incomplete": hidden,
        "machine_id": machine.id,
        "machine_name": machine.name,
        "catalog": raw_catalog,
    });
    let keys = vec![
        owner_settings::role_dependency_key(conversation_id),
        owner_settings::machine_dependency_key(machine.id),
        format!("value:opencode:{}", machine.id),
    ];
    settings_evidence::attach_dependencies(&mut *conn, &mut basis, &keys).await?;
    let projection_hash = settings_evidence::hash_json(&base);
    let access_fingerprint =
        settings_evidence::access_hash(json!({"owner": owner, "machine": machine.id}));
    let binding = EvidenceBinding {
        kind: "opencode".to_owned(),
        resource_id: Some(machine.id),
        projection_hash,
        visible_revision: projected.revision,
        basis,
        access_fingerprint,
    };
    Ok(OpenCodeSnapshot {
        projected,
        base,
        binding,
        hidden,
    })
}

pub async fn read_opencode(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: OpenCodeReadArgs = super::parse_arguments("settings.opencode", arguments)?;
    let requested_limit = match args.limit {
        Some(value) if (1..=owner_settings::MAX_SETTINGS_PAGE as i64).contains(&value) => {
            Some(value as usize)
        }
        Some(_) => return Err(invalid("limit must be between 1 and 50")),
        None => None,
    };
    let mut conn = context.pool.acquire().await?;
    let role = owner_settings::current_role(&mut conn, caller).await?;
    drop(conn);
    let machine = opencode_machine(context, caller, args.machine_id.as_deref()).await?;
    let reply = opencode_preview(context, machine.id, machine.setting.as_ref()).await;
    let mut state_conn = context.pool.acquire().await?;
    let snapshot = opencode_snapshot(
        &mut state_conn,
        caller.owner_id,
        caller.conversation_id,
        &machine,
        &reply,
    )
    .await?;
    let OpenCodeSnapshot {
        projected,
        base,
        binding,
        hidden: _,
    } = snapshot;
    let OpenCodeProjection {
        machine_name,
        setting,
        revision,
        providers,
        local,
        selected_models,
        unavailable_reason,
    } = projected;
    let fingerprint = owner_settings::items_fingerprint(std::slice::from_ref(&base));
    let rights_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let (offset, limit) = if let Some(token) = args.cursor.as_deref() {
        let Some(state) = owner_settings::load_named_list_cursor(token) else {
            return Err(invalid("refresh_selection: read the setting again"));
        };
        if state.owner_id != caller.owner_id
            || state.conversation_id != caller.conversation_id
            || state.key != "opencode_patterns"
            || state.rights_fingerprint != rights_fingerprint
            || state.fingerprint != fingerprint
        {
            return Err(invalid("refresh_selection: read the setting again"));
        }
        if let Some(limit) = requested_limit
            && limit != state.limit
        {
            return Err(invalid("limit does not match the continuation"));
        }
        (state.offset, state.limit)
    } else {
        (
            0,
            requested_limit.unwrap_or(owner_settings::DEFAULT_SETTINGS_PAGE),
        )
    };
    let mut units: Vec<OpenCodeUnit> = Vec::new();
    for (field_local, value) in [(false, setting.as_ref()), (true, local.as_ref())] {
        if let Some(value) = value {
            for id in &value.providers {
                units.push(OpenCodeUnit::ConfiguredProvider {
                    local: field_local,
                    id: id.clone(),
                });
            }
            for (provider, patterns) in &value.provider_models {
                for pattern in patterns {
                    units.push(OpenCodeUnit::Pattern {
                        local: field_local,
                        provider: provider.clone(),
                        pattern: pattern.clone(),
                    });
                }
            }
        }
    }
    for provider in providers {
        units.push(OpenCodeUnit::LiveProvider(provider));
    }
    let total = units.len();
    let base_bytes = serde_json::to_vec(&base).map_or(usize::MAX, |bytes| bytes.len());
    if args.cursor.is_none()
        && total <= limit
        && base_bytes + 128 <= owner_settings::MAX_SETTINGS_PAGE_BYTES
    {
        let token = settings_evidence::issue_read_proof(
            &mut state_conn,
            caller,
            &rights_fingerprint,
            &binding,
        )
        .await?;
        let mut answer = base.clone();
        answer["value_complete"] = json!(true);
        answer["read_proof"] = json!(token);
        return Ok(answer);
    }
    let editor = format!("/machines?machine={}", machine.id);
    let replacement_bytes = opencode_proposal_bytes(
        &setting,
        revision,
        machine.id != caller.machine_id,
        machine.id,
    );
    let call_guidance = (replacement_bytes > canterlot_proto::limits::MAX_AGENT_CALL_BYTES)
        .then_some(replacement_bytes);
    let start = offset.min(total);
    if total == 0 || start >= total {
        settings_evidence::mark_read_incomplete(
            &mut state_conn,
            caller,
            "opencode",
            Some(machine.id),
        )
        .await?;
        return Ok(opencode_manual(&base, &[], base_bytes, machine.id));
    }
    let remaining = total - start;
    let mut take = remaining.min(limit).max(1);
    loop {
        let has_more = start + take < total;
        let placeholder = if has_more {
            json!("x".repeat(32))
        } else {
            Value::Null
        };
        let slice = &units[start..start + take];
        let live_providers: Vec<Value> = slice
            .iter()
            .filter_map(|unit| match unit {
                OpenCodeUnit::LiveProvider(provider) => Some(provider.clone()),
                _ => None,
            })
            .collect();
        let setting_provider_ids: Vec<String> = slice
            .iter()
            .filter_map(|unit| match unit {
                OpenCodeUnit::ConfiguredProvider { local: false, id } => Some(id.clone()),
                _ => None,
            })
            .collect();
        let local_provider_ids: Vec<String> = slice
            .iter()
            .filter_map(|unit| match unit {
                OpenCodeUnit::ConfiguredProvider { local: true, id } => Some(id.clone()),
                _ => None,
            })
            .collect();
        let setting_patterns: Vec<(String, String)> = slice
            .iter()
            .filter_map(|unit| match unit {
                OpenCodeUnit::Pattern {
                    local: false,
                    provider,
                    pattern,
                } => Some((provider.clone(), pattern.clone())),
                _ => None,
            })
            .collect();
        let local_patterns: Vec<(String, String)> = slice
            .iter()
            .filter_map(|unit| match unit {
                OpenCodeUnit::Pattern {
                    local: true,
                    provider,
                    pattern,
                } => Some((provider.clone(), pattern.clone())),
                _ => None,
            })
            .collect();
        let partial_setting = setting
            .as_ref()
            .map(|original| opencode_partial(original, &setting_provider_ids, &setting_patterns))
            .unwrap_or(Value::Null);
        let partial_local = local
            .as_ref()
            .map(|original| opencode_partial(original, &local_provider_ids, &local_patterns))
            .unwrap_or(Value::Null);
        let mut answer = json!({
            "machine_id": machine.id,
            "machine_name": machine_name.clone(),
            "setting": partial_setting,
            "revision": revision,
            "unavailable_reason": unavailable_reason.clone(),
            "providers": live_providers.clone(),
            "local": partial_local,
            "models": selected_models,
            "value_complete": !has_more,
            "read_proof": json!("x".repeat(32)),
            "next_cursor": placeholder,
            "page": {"limit": limit, "count": take, "total": total,
                     "has_more": has_more, "next_cursor": placeholder},
        });
        if let Some(wrapper_bytes) = call_guidance {
            attach_opencode_call_guidance(&mut answer, &editor, wrapper_bytes);
        }
        let bytes = serde_json::to_vec(&answer).map_or(usize::MAX, |bytes| bytes.len());
        if bytes <= owner_settings::MAX_SETTINGS_PAGE_BYTES {
            if has_more {
                settings_evidence::mark_read_incomplete(
                    &mut state_conn,
                    caller,
                    "opencode",
                    Some(machine.id),
                )
                .await?;
                let token =
                    owner_settings::make_named_list_cursor(owner_settings::NamedListState {
                        owner_id: caller.owner_id,
                        conversation_id: caller.conversation_id,
                        key: "opencode_patterns".to_owned(),
                        rights_fingerprint: rights_fingerprint.clone(),
                        fingerprint: fingerprint.clone(),
                        offset: start + take,
                        limit,
                        expires_at: chrono::Utc::now() + chrono::TimeDelta::hours(24),
                    });
                answer["next_cursor"] = json!(token);
                answer["page"]["next_cursor"] = json!(token);
                answer["read_proof"] = Value::Null;
            } else {
                let token = settings_evidence::issue_read_proof(
                    &mut state_conn,
                    caller,
                    &rights_fingerprint,
                    &binding,
                )
                .await?;
                answer["read_proof"] = json!(token);
            }
            return Ok(answer);
        }
        if take == 1 {
            settings_evidence::mark_read_incomplete(
                &mut state_conn,
                caller,
                "opencode",
                Some(machine.id),
            )
            .await?;
            let mut manual = opencode_manual(&base, &live_providers, bytes, machine.id);
            if serde_json::to_vec(&manual).map_or(usize::MAX, |bytes| bytes.len())
                > owner_settings::MAX_SETTINGS_PAGE_BYTES
            {
                manual["providers"] = json!([]);
            }
            if serde_json::to_vec(&manual).map_or(usize::MAX, |bytes| bytes.len())
                > owner_settings::MAX_SETTINGS_PAGE_BYTES
            {
                manual["machine_name"] = json!("");
            }
            return Ok(manual);
        }
        take -= 1;
    }
}

pub async fn propose_opencode(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: OpenCodeProposeArgs = super::parse_arguments("settings.propose_opencode", arguments)?;
    let after = args
        .setting
        .map(OpenCodeSetting::canonical)
        .transpose()
        .map_err(|field| invalid(format!("opencode_catalog_invalid: {field}")))?;
    // Причина ложится в событие `request_opened` и в пуш владельцу: секрет туда нельзя.
    if crate::memory::secrets::scan(&args.reason).is_some() {
        return Err(invalid(
            "reason looks_like_secret; ask the owner for secrets with secret_request instead of putting them in a proposal",
        ));
    }
    let machine = opencode_machine(context, caller, args.machine_id.as_deref()).await?;
    let op_key = operation_key(args.operation_key.as_deref(), caller)?;
    let intent = intent_hash(
        "opencode",
        json!({"machine_id": machine.id}),
        &serde_json::to_value(&after).unwrap_or(Value::Null),
        &args.reason,
    );
    let mut conn = context.pool.acquire().await?;
    let role = owner_settings::current_role(&mut conn, caller).await?;
    let access_fingerprint =
        settings_evidence::access_hash(json!({"owner": caller.owner_id, "machine": machine.id}));
    if let Some(answer) = replay_operation(
        &mut conn,
        caller,
        &role,
        &op_key,
        &intent,
        &access_fingerprint,
    )
    .await?
    {
        return Ok(answer);
    }
    let (projected_before, _) = project_opencode_setting(machine.setting.as_ref());
    let projected_revision = opencode_catalog::revision(projected_before.as_ref());
    if args.base_revision != projected_revision {
        return Err(invalid(
            "the setting changed; read canterlot_opencode_catalog again",
        ));
    }
    if after == machine.setting {
        return Err(identical());
    }
    let before_reply = opencode_preview(context, machine.id, machine.setting.as_ref()).await;
    let snapshot = opencode_snapshot(
        &mut conn,
        caller.owner_id,
        caller.conversation_id,
        &machine,
        &before_reply,
    )
    .await?;
    let base_bytes = serde_json::to_vec(&snapshot.base).map_or(usize::MAX, |bytes| bytes.len());
    let mut visible_units = snapshot.projected.providers.len();
    for value in [
        snapshot.projected.setting.as_ref(),
        snapshot.projected.local.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        visible_units += value.providers.len();
        visible_units += value.provider_models.values().map(Vec::len).sum::<usize>();
    }
    let legacy_safe = !snapshot.hidden
        && visible_units <= owner_settings::DEFAULT_SETTINGS_PAGE
        && base_bytes + 128 <= MAX_PAGE_BYTES
        && serde_json::to_vec(&json!({
            "machine_id": machine.id,
            "setting": &after,
            "reason": &args.reason,
            "base_revision": args.base_revision,
        }))
        .is_ok_and(|bytes| bytes.len() <= MAX_CALL_BYTES.saturating_sub(256));
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let proof_token = settings_evidence::authorize_replacement(
        &mut conn,
        caller,
        &role_fingerprint,
        &args.read_proof,
        &snapshot.binding,
        legacy_safe,
    )
    .await?;
    ensure_can_propose(&role)?;
    drop(conn);
    if snapshot.hidden {
        return Err(invalid(
            "this setting can only be changed in the app right now",
        ));
    }
    let after_reply = opencode_preview(context, machine.id, after.as_ref()).await;
    // Машине не на связи предложить можно, а старому воркеру и машине без OpenCode — нет.
    match crate::http::opencode_catalog::unavailable_reason(&after_reply).as_deref() {
        Some("capability_missing") => {
            return Err(invalid(
                "capability_missing: the worker of this machine is too old for this setting",
            ));
        }
        Some("not_configured") => {
            return Err(invalid("not_configured: this machine has no OpenCode"));
        }
        _ => {}
    }
    let count = |reply: &Result<canterlot_proto::worker::v1::OpenCodeCatalogOverview, _>| {
        reply
            .as_ref()
            .ok()
            .filter(|overview| overview.error.is_empty() && overview.agent_catalog.is_some())
            .map(opencode_visible_models_count)
    };
    let local = after_reply
        .as_ref()
        .ok()
        .and_then(|overview| overview.local.as_ref())
        .map(OpenCodeSetting::from_message);
    let (local, _) = project_opencode_setting(local.as_ref());
    let (before_projected, _) = project_opencode_setting(machine.setting.as_ref());
    open_proposal(
        context,
        caller,
        SettingsProposal::OpencodeCatalog {
            machine_id: machine.id,
            machine_name: project_machine_display(machine.id, &machine.name),
            before: before_projected,
            models_before: count(&before_reply),
            models_after: count(&after_reply),
            after,
            local,
            reason: args.reason,
            base_revision: args.base_revision,
        },
        ProposalBasis {
            binding: snapshot.binding,
            role_fingerprint,
            proof_token,
            operation_key: op_key,
            intent_hash: intent,
        },
        go_pair::NativePairRuntime::unavailable(),
    )
    .await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingProposeArgs {
    setting: String,
    after: Value,
    reason: String,
    base_revision: i64,
    snippet_id: Option<String>,
    schedule_id: Option<String>,
    go_pair: Option<go_pair::GoPairSelectorArgs>,
    go_account: Option<String>,
    go_registration: Option<go_registration::GoRegistrationSelectorArgs>,
    go_legacy_conversion: Option<go_legacy_conversion::GoLegacyConversionSelectorArgs>,
    #[serde(
        default,
        deserialize_with = "settings_evidence::deserialize_read_proof"
    )]
    read_proof: ProofArg,
    operation_key: Option<String>,
}

fn setting_id(raw: &str) -> Result<owner_settings::SettingId, ToolError> {
    owner_settings::SettingId::parse(raw).ok_or_else(|| {
        invalid(format!(
            "unknown setting '{raw}'; call settings.read without `setting` to list the ids"
        ))
    })
}

/// `snippet_id` есть только у настройки `snippet`.
fn snippet_id(id: owner_settings::SettingId, raw: Option<&str>) -> Result<Option<Uuid>, ToolError> {
    if id != owner_settings::SettingId::Snippet {
        return match raw {
            Some(_) => Err(invalid("snippet_id is only for the snippet setting")),
            None => Ok(None),
        };
    }
    raw.map(|raw| {
        Uuid::parse_str(raw).map_err(|_| invalid("snippet_id must be a UUID from settings.read"))
    })
    .transpose()
}

/// `schedule_id` есть только у настройки `schedule`.
fn schedule_id(
    id: owner_settings::SettingId,
    raw: Option<&str>,
) -> Result<Option<Uuid>, ToolError> {
    if id != owner_settings::SettingId::Schedule {
        return match raw {
            Some(_) => Err(invalid("schedule_id is only for the schedule setting")),
            None => Ok(None),
        };
    }
    raw.map(|raw| {
        Uuid::parse_str(raw).map_err(|_| invalid("schedule_id must be a UUID from settings.read"))
    })
    .transpose()
}

fn schedule_tool_error(error: crate::schedules::ScheduleError) -> ToolError {
    match error {
        crate::schedules::ScheduleError::Db(error) => error.into(),
        other => invalid(format!("schedule: {other}")),
    }
}

/// Текущее значение настройки и его ревизия; без `setting` — опись видов по роли.
pub async fn read_setting(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    owner_settings::read_settings_tool(context, caller, arguments).await
}

/// Чтение настроек в аутентифицированном вызове с доверенным контекстом Go.
pub(crate) async fn read_setting_authenticated(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
    go_live: owner_settings::GoLiveReadContext,
) -> Result<Value, ToolError> {
    owner_settings::read_settings_tool_with_go_live(context, caller, arguments, Some(go_live)).await
}

fn legacy_setting_safe(
    id: owner_settings::SettingId,
    snippet: Option<Uuid>,
    schedule: Option<Uuid>,
    evidence: &owner_settings::SettingEvidence,
    after: &Value,
) -> bool {
    if evidence.hidden {
        return false;
    }
    let base_revision = evidence.current.revision;
    if proposal_bytes(id.as_str(), after, base_revision) > MAX_CALL_BYTES.saturating_sub(256) {
        return false;
    }
    let visible_bytes =
        serde_json::to_vec(&evidence.current.value).map_or(usize::MAX, |bytes| bytes.len());
    let creating = matches!(
        id,
        owner_settings::SettingId::Snippet | owner_settings::SettingId::Schedule
    ) && snippet.is_none()
        && schedule.is_none();
    if creating {
        return true;
    }
    if matches!(
        id,
        owner_settings::SettingId::Snippet | owner_settings::SettingId::Schedule
    ) {
        if visible_bytes > 3_000 {
            return false;
        }
        if id == owner_settings::SettingId::Schedule {
            let raw_revision = evidence.basis["raw_revision"].as_i64();
            if raw_revision != Some(base_revision) {
                return false;
            }
        }
    }
    visible_bytes + 2048 <= MAX_PAGE_BYTES
}

pub async fn propose_setting(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    propose_setting_with_go_live(context, caller, arguments, None).await
}

pub(crate) async fn propose_setting_authenticated(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
    go_live: owner_settings::GoLiveReadContext,
) -> Result<Value, ToolError> {
    propose_setting_with_go_live(context, caller, arguments, Some(go_live)).await
}

async fn propose_setting_with_go_live(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
    go_live: Option<owner_settings::GoLiveReadContext>,
) -> Result<Value, ToolError> {
    let args: SettingProposeArgs = super::parse_arguments("settings.propose", arguments)?;
    if args.setting == go_permissions::SETTING_ID {
        return propose_go_permissions(context, caller, args, go_live).await;
    }
    if args.go_account.is_some() {
        return Err(invalid("go_account is only for the go_permissions setting"));
    }
    if args.setting != go_legacy_conversion::SETTING_ID && args.go_legacy_conversion.is_some() {
        return Err(invalid(
            "go_legacy_conversion is only for the go_legacy_conversion setting",
        ));
    }
    if args.setting == go_legacy_conversion::SETTING_ID {
        return propose_go_legacy_conversion(context, caller, args, go_live).await;
    }
    if args.setting == owner_settings::go_conversion::SETTING_ID {
        if args.go_registration.is_some() {
            return Err(invalid(
                "go_registration is only for the go_registration setting",
            ));
        }
        return Err(invalid("go_conversion is read-only and cannot be proposed"));
    }
    if args.setting == go_registration::SETTING_ID {
        return propose_go_registration(context, caller, args, go_live).await;
    }
    if args.setting == go_pair::SETTING_ID {
        if args.go_registration.is_some() {
            return Err(invalid(
                "go_registration is only for the go_registration setting",
            ));
        }
        return propose_go_native_pair(context, caller, args, go_live).await;
    }
    if args.go_pair.is_some() {
        return Err(invalid("go_pair is only for the go_native_pair setting"));
    }
    if args.go_registration.is_some() {
        return Err(invalid(
            "go_registration is only for the go_registration setting",
        ));
    }
    let id = setting_id(&args.setting)?;
    let snippet = snippet_id(id, args.snippet_id.as_deref())?;
    let schedule = schedule_id(id, args.schedule_id.as_deref())?;
    if id == owner_settings::SettingId::Snippet && snippet.is_none() && args.base_revision != 0 {
        return Err(invalid(
            "base_revision must be 0 when creating a snippet; read settings.read without snippet_id",
        ));
    }
    if id == owner_settings::SettingId::Schedule && schedule.is_none() && args.base_revision != 0 {
        return Err(invalid(
            "base_revision must be 0 when creating a schedule; read settings.read without schedule_id",
        ));
    }
    if matches!(
        id,
        owner_settings::SettingId::CloudBudget | owner_settings::SettingId::CloudBlock
    ) && context.cloud.is_none()
    {
        return Err(invalid(
            "the cloud is not configured on this hub; ask the owner to enable it in hub.toml",
        ));
    }
    // Причина ложится в событие `request_opened` и в пуш владельцу: секрет туда нельзя.
    if crate::memory::secrets::scan(&args.reason).is_some() {
        return Err(invalid(
            "reason looks_like_secret; ask the owner for secrets with secret_request instead of putting them in a proposal",
        ));
    }
    let mut conn = context.pool.acquire().await?;
    let agent_session =
        owner_settings::agent_caller(&mut conn, caller.owner_id, caller.conversation_id).await?;
    let mut schedule_value_opt: Option<crate::schedules::agent::ScheduleValue> = None;
    let mut proposed_schedule_target: Option<crate::schedules::ScheduleTarget> = None;
    let mut after = if id == owner_settings::SettingId::Schedule {
        let value = crate::schedules::agent::canonical_value(
            &mut conn,
            caller.owner_id,
            args.after.clone(),
            Utc::now(),
        )
        .await
        .map_err(invalid)?;
        proposed_schedule_target = Some(value.target.clone());
        let encoded =
            serde_json::to_value(&value).map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
        schedule_value_opt = Some(value);
        encoded
    } else {
        owner_settings::canonical(id, &args.after).map_err(invalid)?
    };
    let role = owner_settings::current_role(&mut conn, caller).await?;
    let evidence =
        owner_settings::setting_evidence(context, caller, &role, id, snippet, schedule, &mut conn)
            .await?;
    let current = evidence.current.clone();
    let op_key = operation_key(args.operation_key.as_deref(), caller)?;
    let intent = intent_hash(
        id.as_str(),
        json!({
            "setting": id.as_str(),
            "snippet_id": snippet,
            "schedule_id": schedule,
        }),
        &after,
        &args.reason,
    );
    if let Some(answer) = replay_operation(
        &mut conn,
        caller,
        &role,
        &op_key,
        &intent,
        &evidence.access_fingerprint,
    )
    .await?
    {
        return Ok(answer);
    }
    if id == owner_settings::SettingId::Schedule {
        let agent_session = agent_session.ok_or_else(|| invalid("conversation_closed"))?;
        let schedule_context = agent_session.context(
            caller.owner_id,
            caller.conversation_id,
            &context.config,
            Some(&context.registry),
        );
        let mut value = schedule_value_opt
            .take()
            .ok_or_else(|| ToolError::new(ToolErrorCode::Internal))?;
        match schedule {
            Some(id) => {
                // Значение карточки скрывает предпроверку, поэтому ограничение проверяем
                // по настоящей строке расписания.
                let before = crate::schedules::get_scoped(
                    &mut conn,
                    caller.owner_id,
                    id,
                    schedule_context.domain,
                )
                .await?
                .ok_or_else(|| invalid("not_found"))?;
                // Пропущенное поле в правке сохраняет прежний выбор и остаётся
                // видимым владельцу в карточке «до → после».
                if value.go_intent.is_none() {
                    value.go_intent = before.go_intent.clone().map(Some);
                    value.go_account = before.go_account.clone();
                    after = serde_json::to_value(&value)
                        .map_err(|_| ToolError::new(ToolErrorCode::Internal))?;
                }
                let effective = match value.go_intent.as_ref() {
                    None | Some(None) => crate::schedules::ScheduleGoIntent::Absent,
                    Some(Some(wire)) => crate::schedules::ScheduleGoIntent::try_from(wire.clone())
                        .map_err(schedule_tool_error)?,
                };
                crate::schedules::validate_agent_go_intent_proposal(
                    &mut conn,
                    caller.owner_id,
                    &value.target,
                    &effective,
                    &context.registry,
                )
                .await
                .map_err(schedule_tool_error)?;
                let proposed = crate::schedules::agent::ScheduleDraft::from_value(&value);
                let before = crate::schedules::agent::ScheduleDraft::from_schedule(&before);
                crate::schedules::agent::check_edit(
                    &mut conn,
                    &before,
                    &proposed,
                    Utc::now(),
                    &schedule_context,
                )
                .await
                .map_err(schedule_tool_error)?;
            }
            None => {
                let effective = match value.go_intent.as_ref() {
                    None | Some(None) => crate::schedules::ScheduleGoIntent::Absent,
                    Some(Some(wire)) => crate::schedules::ScheduleGoIntent::try_from(wire.clone())
                        .map_err(schedule_tool_error)?,
                };
                crate::schedules::validate_agent_go_intent_proposal(
                    &mut conn,
                    caller.owner_id,
                    &value.target,
                    &effective,
                    &context.registry,
                )
                .await
                .map_err(schedule_tool_error)?;
                let proposed = crate::schedules::agent::ScheduleDraft::from_value(&value);
                crate::schedules::agent::check_new(
                    &mut conn,
                    &proposed,
                    Utc::now(),
                    &schedule_context,
                )
                .await
                .map_err(schedule_tool_error)?;
            }
        }
    }
    if id == owner_settings::SettingId::CloudBudget {
        after["spent_kopecks"] = current.value["spent_kopecks"].clone();
    }
    if args.base_revision != current.revision {
        return Err(invalid(format!(
            "the setting changed (base revision {}, current {}); read canterlot_settings again",
            args.base_revision, current.revision
        )));
    }
    if id == owner_settings::SettingId::OwnerReserve {
        let before = current.value["reserve_remaining_pct"]
            .as_u64()
            .and_then(|value| u16::try_from(value).ok());
        let next = after["reserve_remaining_pct"]
            .as_u64()
            .and_then(|value| u16::try_from(value).ok());
        if let (Some(before), Some(next)) = (before, next)
            && let Err(message) = owner_settings::reserve_decrease_allowed(before, next)
        {
            return Err(invalid(message));
        }
    }
    let same = if id == owner_settings::SettingId::Schedule {
        crate::schedules::agent::without_display(&current.value)
            == crate::schedules::agent::without_display(&after)
    } else {
        current.value == after
    };
    if same {
        return Err(identical());
    }
    let read_binding = owner_settings::setting_evidence_binding(id, snippet, schedule, &evidence);
    let legacy_safe = legacy_setting_safe(id, snippet, schedule, &evidence, &after);
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let proof_token = settings_evidence::authorize_replacement(
        &mut conn,
        caller,
        &role_fingerprint,
        &args.read_proof,
        &read_binding,
        legacy_safe,
    )
    .await?;
    let mut binding = read_binding;
    if let Some(target) = proposed_schedule_target.as_ref() {
        // Доказательство чтения относится к прочитанному предмету, а основание
        // предложения дополнительно привязывает предложенную цель.
        let keys = owner_settings::schedule_target_dependency_keys(target);
        if !settings_evidence::extend_dependencies(&mut conn, &mut binding.basis, &keys).await? {
            return Err(settings_evidence::refresh_error());
        }
    }
    ensure_can_propose(&role)?;
    if evidence.hidden {
        return Err(invalid(
            "this setting can only be changed in the app right now",
        ));
    }
    drop(conn);
    open_proposal(
        context,
        caller,
        SettingsProposal::setting(
            id,
            owner_settings::SettingChange {
                before: current.value,
                after,
                reason: args.reason,
                base_revision: args.base_revision,
                snippet_id: snippet,
                schedule_id: schedule,
            },
        ),
        ProposalBasis {
            binding,
            role_fingerprint,
            proof_token,
            operation_key: op_key,
            intent_hash: intent,
        },
        go_pair::NativePairRuntime::unavailable(),
    )
    .await
}

async fn propose_go_registration(
    context: &ToolContext,
    caller: &Caller,
    args: SettingProposeArgs,
    go_live: Option<owner_settings::GoLiveReadContext>,
) -> Result<Value, ToolError> {
    if args.snippet_id.is_some() {
        return Err(invalid("snippet_id is only for the snippet setting"));
    }
    if args.schedule_id.is_some() {
        return Err(invalid("schedule_id is only for the schedule setting"));
    }
    if args.go_pair.is_some() {
        return Err(invalid("go_pair is only for the go_native_pair setting"));
    }
    if args.after != json!({"action": "register"}) {
        return Err(invalid(
            "go_registration: after must be {\"action\":\"register\"}",
        ));
    }
    let Some(target) = args.go_registration.as_ref() else {
        return Err(invalid(
            "go_registration is required for the go_registration setting",
        ));
    };
    let selector = go_registration::parse_selector(target)?;
    if crate::memory::secrets::scan(&args.reason).is_some() {
        return Err(invalid(
            "reason looks_like_secret; ask the owner for secrets with secret_request instead of putting them in a proposal",
        ));
    }
    let Some(live) = go_live else {
        return Err(go_registration::capability_missing());
    };
    if !live.direct_poll || !context.registry.go_direct_poll() {
        return Err(go_registration::capability_missing());
    }
    let mut conn = context.pool.acquire().await?;
    let role = owner_settings::current_role(&mut conn, caller).await?;
    ensure_can_propose(&role)?;
    let Some(restore) = go_pair::current_restore_generation(&mut conn).await? else {
        return Err(go_registration::capability_missing());
    };
    if live.restore_generation != restore {
        return Err(go_registration::capability_missing());
    }
    let known_machine: bool =
        sqlx::query_scalar("select exists(select 1 from machines where id=$1 and owner_id=$2)")
            .bind(selector.polling_machine_id)
            .bind(caller.owner_id)
            .fetch_one(&mut *conn)
            .await?;
    if !known_machine {
        return Err(invalid(
            "go_registration polling_machine_id is not a known owner machine",
        ));
    }
    let op_key = operation_key(args.operation_key.as_deref(), caller)?;
    let intent = intent_hash(
        "go_registration",
        json!({
            "kind": "fresh",
            "account": selector.account,
            "polling_machine_id": selector.polling_machine_id.to_string(),
        }),
        &json!({"action": "register"}),
        &args.reason,
    );
    let access = go_registration::access_fingerprint(caller.owner_id);
    if let Some(answer) =
        replay_operation(&mut conn, caller, &role, &op_key, &intent, &access).await?
    {
        return Ok(answer);
    }
    let native_gate = live.enabled && context.registry.schedule_release.go_native_execution();
    let Some((current_view, _)) = go_registration::build_preview(
        &mut conn,
        caller.owner_id,
        &selector,
        None,
        context.limits.as_ref(),
        go_registration::PreviewRuntime {
            registry: Some(&context.registry),
            native_gate,
            restore,
        },
    )
    .await?
    else {
        return Err(settings_evidence::refresh_error());
    };
    if !go_registration::ready(&current_view) {
        return Err(go_registration::not_ready(&current_view));
    }
    let ProofArg::Token(token) = &args.read_proof else {
        return Err(settings_evidence::refresh_error());
    };
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let proof_basis = settings_evidence::load_authorized_read_proof_basis(
        &mut conn,
        caller,
        &role_fingerprint,
        token,
        go_registration::KIND,
        Some(selector.polling_machine_id),
        &access,
    )
    .await?;
    let Some(pin) = go_registration::pin_from_basis(&proof_basis) else {
        return Err(settings_evidence::refresh_error());
    };
    if pin.selector != selector || pin.restore_generation != restore {
        return Err(settings_evidence::refresh_error());
    }
    let Some((view, saved)) = go_registration::build_preview(
        &mut conn,
        caller.owner_id,
        &selector,
        Some(pin.confirmation_id),
        context.limits.as_ref(),
        go_registration::PreviewRuntime {
            registry: Some(&context.registry),
            native_gate,
            restore,
        },
    )
    .await?
    else {
        return Err(settings_evidence::refresh_error());
    };
    if !go_registration::ready(&view) {
        return Err(go_registration::not_ready(&view));
    }
    let Some(evidence) = go_registration::evidence_from_view(
        &mut conn,
        caller.owner_id,
        caller.conversation_id,
        &selector,
        saved,
        restore,
        &view,
    )
    .await?
    else {
        return Err(go_registration::not_ready(&view));
    };
    let proof_token = settings_evidence::authorize_replacement(
        &mut conn,
        caller,
        &role_fingerprint,
        &args.read_proof,
        &evidence.binding,
        false,
    )
    .await?;
    if args.base_revision != evidence.revision {
        return Err(invalid(format!(
            "the setting changed (base revision {}, current {}); read canterlot_settings again",
            args.base_revision, evidence.revision
        )));
    }
    let before = evidence.projection;
    let after = go_registration::registration_after(&before);
    drop(conn);
    let runtime = go_pair::NativePairRuntime {
        registry: Some(&context.registry),
        gate_enabled: native_gate,
        direct_poll: live.direct_poll && context.registry.go_direct_poll(),
        restore_generation: Some(live.restore_generation),
    };
    open_proposal(
        context,
        caller,
        SettingsProposal::GoRegistration(owner_settings::SettingChange {
            before,
            after,
            reason: args.reason,
            base_revision: args.base_revision,
            snippet_id: None,
            schedule_id: None,
        }),
        ProposalBasis {
            binding: evidence.binding,
            role_fingerprint,
            proof_token,
            operation_key: op_key,
            intent_hash: intent,
        },
        runtime,
    )
    .await
}

async fn propose_go_permissions(
    context: &ToolContext,
    caller: &Caller,
    args: SettingProposeArgs,
    go_live: Option<owner_settings::GoLiveReadContext>,
) -> Result<Value, ToolError> {
    if args.snippet_id.is_some() {
        return Err(invalid("snippet_id is only for the snippet setting"));
    }
    if args.schedule_id.is_some() {
        return Err(invalid("schedule_id is only for the schedule setting"));
    }
    if args.go_pair.is_some() {
        return Err(invalid("go_pair is only for the go_native_pair setting"));
    }
    if args.go_registration.is_some() {
        return Err(invalid(
            "go_registration is only for the go_registration setting",
        ));
    }
    if args.go_legacy_conversion.is_some() {
        return Err(invalid(
            "go_legacy_conversion is only for the go_legacy_conversion setting",
        ));
    }
    let selector = go_permissions::parse_selector(args.go_account.as_deref())?;
    let patch = go_permissions::parse_after(&args.after)?;
    if crate::memory::secrets::scan(&args.reason).is_some() {
        return Err(invalid(
            "reason looks_like_secret; ask the owner for secrets with secret_request instead of putting them in a proposal",
        ));
    }
    let Some(live) = go_live else {
        return Err(go_permissions::capability_missing());
    };
    let mut conn = context.pool.acquire().await?;
    let role = owner_settings::current_role(&mut conn, caller).await?;
    ensure_can_propose(&role)?;
    let Some(restore) = go_pair::current_restore_generation(&mut conn).await? else {
        return Err(go_permissions::capability_missing());
    };
    if live.restore_generation != restore {
        return Err(go_permissions::capability_missing());
    }
    let op_key = operation_key(args.operation_key.as_deref(), caller)?;
    let mut intent_after = serde_json::Map::new();
    intent_after.insert(patch.toggle.field().to_owned(), Value::Bool(patch.value));
    let intent = intent_hash(
        "go_permissions",
        json!({"account": selector.account}),
        &Value::Object(intent_after),
        &args.reason,
    );
    let access = go_permissions::access_fingerprint(caller.owner_id);
    if let Some(answer) =
        replay_operation(&mut conn, caller, &role, &op_key, &intent, &access).await?
    {
        return Ok(answer);
    }
    let facts = match go_permissions::facts_in_tx(
        &mut conn,
        caller.owner_id,
        caller.conversation_id,
        &role,
        &selector.account,
        context.limits.as_ref(),
    )
    .await
    {
        Ok(Some(facts)) => facts,
        Ok(None) => return Err(invalid("not_found")),
        Err(crate::go_sources::GoSourcesError::Db(error)) => return Err(error.into()),
        Err(_) => {
            return Err(ToolError::with_message(
                ToolErrorCode::Internal,
                "go_permissions_unavailable",
            ));
        }
    };
    if !facts.incomplete.is_empty() {
        return Err(invalid(format!(
            "go_permissions_incomplete: {}",
            facts.incomplete.join(",")
        )));
    }
    let before = go_permissions::projection_for(&facts);
    let Some(after) = go_permissions::after_projection(&before, &facts, patch) else {
        let no_op = match patch.toggle {
            go_permissions::PermissionToggle::AutoEnabled => facts.auto_enabled == patch.value,
            go_permissions::PermissionToggle::DelegatesAllowed => {
                facts.delegates_allowed == patch.value
            }
        };
        if no_op {
            return Err(identical());
        }
        return Err(invalid("go_permissions_incomplete"));
    };
    let Some(binding) = go_permissions::evidence_for_complete_facts(
        &mut conn,
        &facts,
        caller.owner_id,
        caller.conversation_id,
    )
    .await?
    else {
        return Err(invalid("go_permissions_incomplete"));
    };
    if args.base_revision != binding.visible_revision {
        return Err(invalid(format!(
            "the setting changed (base revision {}, current {}); read canterlot_settings again",
            args.base_revision, binding.visible_revision
        )));
    }
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let proof_token = settings_evidence::authorize_replacement(
        &mut conn,
        caller,
        &role_fingerprint,
        &args.read_proof,
        &binding,
        false,
    )
    .await?;
    if proposal_bytes(go_permissions::SETTING_ID, &after, args.base_revision)
        > MAX_CALL_BYTES.saturating_sub(256)
    {
        return Err(invalid(
            "go_permissions_too_large: proposal exceeds the agent call limit",
        ));
    }
    drop(conn);
    open_proposal(
        context,
        caller,
        SettingsProposal::GoPermissions(owner_settings::SettingChange {
            before,
            after,
            reason: args.reason,
            base_revision: args.base_revision,
            snippet_id: None,
            schedule_id: None,
        }),
        ProposalBasis {
            binding,
            role_fingerprint,
            proof_token,
            operation_key: op_key,
            intent_hash: intent,
        },
        go_pair::NativePairRuntime::unavailable(),
    )
    .await
}

async fn propose_go_legacy_conversion(
    context: &ToolContext,
    caller: &Caller,
    args: SettingProposeArgs,
    go_live: Option<owner_settings::GoLiveReadContext>,
) -> Result<Value, ToolError> {
    if args.snippet_id.is_some() {
        return Err(invalid("snippet_id is only for the snippet setting"));
    }
    if args.schedule_id.is_some() {
        return Err(invalid("schedule_id is only for the schedule setting"));
    }
    if args.go_pair.is_some() {
        return Err(invalid("go_pair is only for the go_native_pair setting"));
    }
    if args.go_registration.is_some() {
        return Err(invalid(
            "go_registration is only for the go_registration setting",
        ));
    }
    if args.after != json!({"action": "convert"}) {
        return Err(invalid(
            "go_legacy_conversion: after must be {\"action\":\"convert\"}",
        ));
    }
    let Some(target) = args.go_legacy_conversion.as_ref() else {
        return Err(invalid(
            "go_legacy_conversion is required for the go_legacy_conversion setting",
        ));
    };
    let selector = go_legacy_conversion::parse_selector(target)?;
    if crate::memory::secrets::scan(&args.reason).is_some() {
        return Err(invalid(
            "reason looks_like_secret; ask the owner for secrets with secret_request instead of putting them in a proposal",
        ));
    }
    let Some(live) = go_live else {
        return Err(go_legacy_conversion::capability_missing());
    };
    if !live.direct_poll || !context.registry.go_direct_poll() {
        return Err(go_legacy_conversion::capability_missing());
    }
    let mut conn = context.pool.acquire().await?;
    let role = owner_settings::current_role(&mut conn, caller).await?;
    ensure_can_propose(&role)?;
    let Some(restore) = go_pair::current_restore_generation(&mut conn).await? else {
        return Err(go_legacy_conversion::capability_missing());
    };
    if live.restore_generation != restore {
        return Err(go_legacy_conversion::capability_missing());
    }
    let known_machine: bool =
        sqlx::query_scalar("select exists(select 1 from machines where id=$1 and owner_id=$2)")
            .bind(selector.polling_machine_id)
            .bind(caller.owner_id)
            .fetch_one(&mut *conn)
            .await?;
    if !known_machine {
        return Err(invalid(
            "go_legacy_conversion polling_machine_id is not a known owner machine",
        ));
    }
    let op_key = operation_key(args.operation_key.as_deref(), caller)?;
    let intent = intent_hash(
        "go_legacy_conversion",
        json!({
            "kind": "conversion",
            "account": selector.account,
            "polling_machine_id": selector.polling_machine_id.to_string(),
        }),
        &json!({"action": "convert"}),
        &args.reason,
    );
    let access = go_legacy_conversion::access_fingerprint(caller.owner_id);
    if let Some(answer) =
        replay_operation(&mut conn, caller, &role, &op_key, &intent, &access).await?
    {
        return Ok(answer);
    }
    let native_gate = live.enabled && context.registry.schedule_release.go_native_execution();
    let Some((current_view, _, current_impact)) = go_legacy_conversion::build_preview(
        &mut conn,
        caller,
        &role,
        &selector,
        None,
        context.limits.as_ref(),
        go_legacy_conversion::PreviewRuntime {
            registry: Some(&context.registry),
            native_gate,
            restore,
        },
    )
    .await?
    else {
        return Err(settings_evidence::refresh_error());
    };
    if !go_legacy_conversion::ready(&current_view, &current_impact) {
        return Err(go_legacy_conversion::not_ready(&current_view));
    }
    let ProofArg::Token(token) = &args.read_proof else {
        return Err(settings_evidence::refresh_error());
    };
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let proof_basis = settings_evidence::load_authorized_read_proof_basis(
        &mut conn,
        caller,
        &role_fingerprint,
        token,
        go_legacy_conversion::KIND,
        Some(selector.polling_machine_id),
        &access,
    )
    .await?;
    let Some(pin) = go_legacy_conversion::pin_from_basis(&proof_basis) else {
        return Err(settings_evidence::refresh_error());
    };
    if pin.selector != selector || pin.restore_generation != restore {
        return Err(settings_evidence::refresh_error());
    }
    let Some((view, saved, impact)) = go_legacy_conversion::build_preview(
        &mut conn,
        caller,
        &role,
        &selector,
        Some(pin.confirmation_id),
        context.limits.as_ref(),
        go_legacy_conversion::PreviewRuntime {
            registry: Some(&context.registry),
            native_gate,
            restore,
        },
    )
    .await?
    else {
        return Err(settings_evidence::refresh_error());
    };
    if !go_legacy_conversion::ready(&view, &impact) {
        return Err(go_legacy_conversion::not_ready(&view));
    }
    let Some(evidence) = go_legacy_conversion::evidence_from_view(
        &mut conn, caller, &selector, saved, restore, &view, &impact,
    )
    .await?
    else {
        return Err(go_legacy_conversion::not_ready(&view));
    };
    let proof_token = settings_evidence::authorize_replacement(
        &mut conn,
        caller,
        &role_fingerprint,
        &args.read_proof,
        &evidence.binding,
        false,
    )
    .await?;
    if args.base_revision != evidence.revision {
        return Err(invalid(format!(
            "the setting changed (base revision {}, current {}); read canterlot_settings again",
            args.base_revision, evidence.revision
        )));
    }
    let before = evidence.projection;
    let after = go_legacy_conversion::conversion_after(&before);
    drop(conn);
    let runtime = go_pair::NativePairRuntime {
        registry: Some(&context.registry),
        gate_enabled: native_gate,
        direct_poll: live.direct_poll && context.registry.go_direct_poll(),
        restore_generation: Some(live.restore_generation),
    };
    open_proposal(
        context,
        caller,
        SettingsProposal::GoLegacyConversion(owner_settings::SettingChange {
            before,
            after,
            reason: args.reason,
            base_revision: args.base_revision,
            snippet_id: None,
            schedule_id: None,
        }),
        ProposalBasis {
            binding: evidence.binding,
            role_fingerprint,
            proof_token,
            operation_key: op_key,
            intent_hash: intent,
        },
        runtime,
    )
    .await
}

fn go_pair_after_action(after: &Value) -> Result<Option<go_pair::GoPairAction>, ToolError> {
    if after == &json!({"action": "confirm"}) {
        return Ok(None);
    }
    let Some(object) = after.as_object() else {
        return Err(invalid(
            "go_native_pair: after must be {\"action\":\"confirm\"} or {\"action\": one of grant, revoke, grant_owner_auto, revoke_owner_auto, grant_delegate_auto, revoke_delegate_auto}",
        ));
    };
    if object.len() != 1 {
        return Err(invalid("go_native_pair: after must contain only action"));
    }
    let Some(action) = object
        .get("action")
        .and_then(Value::as_str)
        .and_then(go_pair::GoPairAction::parse)
    else {
        return Err(invalid(
            "go_native_pair: after must be {\"action\":\"confirm\"} or {\"action\": one of grant, revoke, grant_owner_auto, revoke_owner_auto, grant_delegate_auto, revoke_delegate_auto}",
        ));
    };
    Ok(Some(action))
}

async fn propose_go_native_pair(
    context: &ToolContext,
    caller: &Caller,
    args: SettingProposeArgs,
    go_live: Option<owner_settings::GoLiveReadContext>,
) -> Result<Value, ToolError> {
    if args.snippet_id.is_some() {
        return Err(invalid("snippet_id is only for the snippet setting"));
    }
    if args.schedule_id.is_some() {
        return Err(invalid("schedule_id is only for the schedule setting"));
    }
    let Some(target) = args.go_pair.as_ref() else {
        return Err(invalid(
            "go_pair is required for the go_native_pair setting",
        ));
    };
    let selector = go_pair::parse_selector(target)?;
    let action = go_pair_after_action(&args.after)?;
    if crate::memory::secrets::scan(&args.reason).is_some() {
        return Err(invalid(
            "reason looks_like_secret; ask the owner for secrets with secret_request instead of putting them in a proposal",
        ));
    }
    let Some(live) = go_live else {
        return Err(go_pair::capability_missing());
    };
    if !live.enabled || !context.registry.schedule_release.go_native_execution() {
        return Err(go_pair::capability_missing());
    }
    let mut conn = context.pool.acquire().await?;
    let role = owner_settings::current_role(&mut conn, caller).await?;
    ensure_can_propose(&role)?;
    let Some(restore) = go_pair::current_restore_generation(&mut conn).await? else {
        return Err(go_pair::capability_missing());
    };
    if live.restore_generation != restore {
        return Err(go_pair::capability_missing());
    }
    let op_key = operation_key(args.operation_key.as_deref(), caller)?;
    let intent_after = match action {
        Some(action) => json!({"action": action.as_str()}),
        None => json!({"action": "confirm"}),
    };
    let intent = intent_hash(
        "go_native_pair",
        json!({
            "machine_id": selector.machine_id.to_string(),
            "harness": selector.harness,
            "profile": selector.profile,
            "usage_source": selector.usage_source,
        }),
        &intent_after,
        &args.reason,
    );
    let access = go_pair::access_fingerprint(caller.owner_id);
    if let Some(answer) =
        replay_operation(&mut conn, caller, &role, &op_key, &intent, &access).await?
    {
        return Ok(answer);
    }
    let Some(snapshot) = go_pair::snapshot_in_tx(
        &mut conn,
        &context.registry,
        caller.owner_id,
        restore,
        &context.limits,
        &selector,
    )
    .await?
    else {
        return Err(invalid("not_found"));
    };
    let (evidence, after) = if let Some(action) = action {
        go_pair::ensure_action_available(&snapshot, action)?;
        let Some(evidence) = go_pair::action_evidence_from_snapshot(
            &mut conn,
            caller.owner_id,
            caller.conversation_id,
            restore,
            &snapshot,
            action,
        )
        .await?
        else {
            return Err(invalid("go_native_pair_action_unsupported"));
        };
        let Some(after) = go_pair::after_projection_for_action(&evidence.projection, action) else {
            return Err(invalid("go_native_pair_action_unsupported"));
        };
        (evidence, after)
    } else {
        if !go_pair::confirmable(&snapshot) {
            return Err(go_pair::not_confirmable());
        }
        let Some(evidence) = go_pair::evidence_from_snapshot(
            &mut conn,
            caller.owner_id,
            caller.conversation_id,
            restore,
            &snapshot,
        )
        .await?
        else {
            return Err(go_pair::not_confirmable());
        };
        let after = go_pair::after_projection(&evidence.projection);
        (evidence, after)
    };
    if args.base_revision != evidence.revision {
        return Err(invalid(format!(
            "the setting changed (base revision {}, current {}); read canterlot_settings again",
            args.base_revision, evidence.revision
        )));
    }
    let role_fingerprint = role.rights_fingerprint(caller.owner_id, caller.conversation_id);
    let proof_token = settings_evidence::authorize_replacement(
        &mut conn,
        caller,
        &role_fingerprint,
        &args.read_proof,
        &evidence.binding,
        false,
    )
    .await?;
    drop(conn);
    let before = evidence.projection;
    let native_pair = go_pair::NativePairRuntime {
        registry: Some(&context.registry),
        gate_enabled: live.enabled && context.registry.schedule_release.go_native_execution(),
        direct_poll: live.direct_poll,
        restore_generation: Some(live.restore_generation),
    };
    open_proposal(
        context,
        caller,
        SettingsProposal::GoNativePair(owner_settings::SettingChange {
            before,
            after,
            reason: args.reason,
            base_revision: args.base_revision,
            snippet_id: None,
            schedule_id: None,
        }),
        ProposalBasis {
            binding: evidence.binding,
            role_fingerprint,
            proof_token,
            operation_key: op_key,
            intent_hash: intent,
        },
        native_pair,
    )
    .await
}

pub(crate) enum ConsentVerdict {
    Allow,
    Stale,
    Expired,
    TargetBlocked,
    GoPermissionRevoked,
}

/// Проверка первого согласия владельца на SettingsChange под уже взятыми
/// блокировками очереди/строки запроса: владелец, срок, роль, доступ, цель,
/// видимое значение, приватное основание и поколения зависимостей.
pub(crate) async fn consent_check_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation: Uuid,
    request: Uuid,
    runtime: BindingRuntime<'_>,
    native_pair: go_pair::NativePairRuntime<'_>,
) -> Result<ConsentVerdict, sqlx::Error> {
    let row: Option<(Uuid, String, String, Value)> = sqlx::query_as(
        "select c.owner_id, r.kind, r.state, r.request_payload
           from requests r
           join conversations c on c.id = r.conversation_id
          where r.id = $1 and r.conversation_id = $2",
    )
    .bind(request)
    .bind(conversation)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((row_owner, kind, state, request_payload)) = row else {
        return Ok(ConsentVerdict::Stale);
    };
    if row_owner != owner || kind != "settings_change" || state != "open" {
        return Ok(ConsentVerdict::Stale);
    }
    if request_expired_in_tx(conn, request).await? {
        return Ok(ConsentVerdict::Expired);
    }
    let Some(stored_basis) = settings_evidence::load_proposal_basis(&mut *conn, request).await?
    else {
        return Ok(ConsentVerdict::Stale);
    };
    if stored_basis.basis_hash != settings_evidence::hash_json(&stored_basis.basis.0) {
        return Ok(ConsentVerdict::Stale);
    }
    let caller = Caller {
        owner_id: owner,
        conversation_id: conversation,
        execution_id: Uuid::nil(),
        machine_id: Uuid::nil(),
        call_id: Uuid::nil(),
    };
    let role = match owner_settings::current_role(&mut *conn, &caller).await {
        Ok(role) => role,
        Err(error) if error.code == ToolErrorCode::Internal => {
            return Err(sqlx::Error::Protocol(error.message));
        }
        Err(_) => return Ok(ConsentVerdict::Stale),
    };
    if role.rights_fingerprint(owner, conversation) != stored_basis.role_fingerprint {
        return Ok(ConsentVerdict::Stale);
    }
    let expected_binding = EvidenceBinding {
        kind: stored_basis.setting_kind.clone(),
        resource_id: stored_basis.resource_id,
        projection_hash: stored_basis.projection_hash.clone(),
        visible_revision: stored_basis.visible_revision,
        basis: stored_basis.basis.0.clone(),
        access_fingerprint: stored_basis.access_fingerprint.clone(),
    };
    let cloud_row = matches!(
        expected_binding.kind.as_str(),
        "setting:cloud_budget" | "setting:cloud_block"
    );
    if cloud_row {
        sqlx::query("select 1 from cloud_budget where singleton for update")
            .execute(&mut *conn)
            .await?;
    }
    let revalidation = revalidate_live_binding_live(
        conn,
        &caller,
        &role,
        &expected_binding,
        runtime,
        native_pair,
    )
    .await?;
    if cloud_row && request_expired_in_tx(conn, request).await? {
        return Ok(ConsentVerdict::Expired);
    }
    if matches!(revalidation, Revalidation::Stale) {
        return Ok(ConsentVerdict::Stale);
    }
    if !crate::go_policy::request_permission_pin_valid_in_tx(conn, owner, request).await? {
        return Ok(ConsentVerdict::GoPermissionRevoked);
    }
    if matches!(revalidation, Revalidation::ScheduleDependenciesChanged) {
        let target = serde_json::from_value::<SettingsProposal>(request_payload)
            .ok()
            .as_ref()
            .and_then(proposed_schedule_target);
        let blocked = match target {
            Some(target) => {
                owner_settings::schedule_target_currently_blocked(
                    conn,
                    owner,
                    conversation,
                    &target,
                )
                .await?
            }
            None => false,
        };
        return Ok(if blocked {
            ConsentVerdict::TargetBlocked
        } else {
            ConsentVerdict::Stale
        });
    }
    Ok(ConsentVerdict::Allow)
}

/// Вместо команды машине: решение выполнит задание хаба.
pub(crate) async fn queue_decision_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    parent: Uuid,
    request: Uuid,
) -> Result<Uuid, sqlx::Error> {
    subs::insert_job(
        conn,
        owner,
        parent,
        Utc::now(),
        &json!({"action": "settings_change", "request_id": request}),
    )
    .await
}

#[derive(Deserialize)]
struct ChangeJob {
    request_id: Uuid,
}

struct Resolution {
    state: RequestState,
    reason: &'static str,
    text: String,
}

fn outcome_text(request: Uuid, outcome: &str, detail: &str) -> String {
    format!(
        "[canterlot] Your settings_change request {request} was {outcome}. {detail} Wait for the owner or start a new proposal."
    )
}

fn note_job(request: Uuid, resolution: &Resolution) -> Value {
    json!({
        "action": "note",
        "text": resolution.text,
        "origin": origin::with_event(
            origin::note_origin(0),
            origin::HubEvent::approval(resolution.reason, request, None, None),
        ),
        "dedupe_key": format!("settings_change:{request}"),
    })
}

/// Цель блокировки строки расписания из payload запроса: только неавторизующий
/// просмотр, окончательная идентичность проверяется после взятия замков.
fn proposed_schedule_target(
    proposal: &SettingsProposal,
) -> Option<crate::schedules::ScheduleTarget> {
    let SettingsProposal::Schedule(change) = proposal else {
        return None;
    };
    let value: crate::schedules::agent::ScheduleValue =
        serde_json::from_value(change.after.clone()).ok()?;
    Some(value.target)
}

pub(crate) fn schedule_lock_target_from_payload(payload: &Value) -> Option<Uuid> {
    if payload.get("setting").and_then(Value::as_str) != Some("schedule") {
        return None;
    }
    let raw = payload.get("schedule_id")?.as_str()?;
    Uuid::parse_str(raw).ok()
}

/// Стабильный неавторизующий поиск вида запроса и строки расписания для
/// предварительного порядка замков; владелец и разговор сверяются в запросе.
pub(crate) async fn settings_request_lock_target(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation: Uuid,
    request: Uuid,
) -> Result<Option<(String, Option<Uuid>)>, sqlx::Error> {
    let row: Option<(String, Value)> = sqlx::query_as(
        "select r.kind,r.request_payload from requests r
           join conversations c on c.id=r.conversation_id
          where r.id=$1 and r.conversation_id=$2 and c.owner_id=$3",
    )
    .bind(request)
    .bind(conversation)
    .bind(owner)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|(kind, payload)| {
        let schedule_id = (kind == "settings_change")
            .then(|| schedule_lock_target_from_payload(&payload))
            .flatten();
        (kind, schedule_id)
    }))
}

pub(crate) async fn lock_schedule_row_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    schedule_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("select id from schedules where id=$1 and owner_id=$2 for update")
        .bind(schedule_id)
        .bind(owner)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(())
}

async fn request_expired_in_tx(
    conn: &mut PgConnection,
    request: Uuid,
) -> Result<bool, sqlx::Error> {
    let expired: bool = sqlx::query_scalar(
        "select coalesce((select expires_at <= clock_timestamp() from requests where id=$1), false)",
    )
    .bind(request)
    .fetch_one(&mut *conn)
    .await?;
    Ok(expired)
}

fn expired_after_wait(request: Uuid) -> Resolution {
    Resolution {
        state: RequestState::Expired,
        reason: "expired",
        text: outcome_text(
            request,
            "expired",
            "The 24-hour deadline passed before the change could be applied; nothing was changed.",
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply(
    conn: &mut PgConnection,
    owner: Uuid,
    parent: Uuid,
    request: Uuid,
    proposal: SettingsProposal,
    correlation: Uuid,
    limits: &crate::config::LimitsConfig,
    cloud_configured: bool,
    config: &SessionToolsConfig,
    registry: Option<&crate::session::Registry>,
    native_pair: go_pair::NativePairRuntime<'_>,
) -> Result<Resolution, SubmitError> {
    let base = proposal.base_revision();
    let changed = |current: i64| Resolution {
        state: RequestState::SettingChanged,
        reason: "setting_changed",
        text: outcome_text(
            request,
            "not applied",
            &format!(
                "The setting changed while the card was open (base revision {base}, current {current}). Read it again and propose the change again."
            ),
        ),
    };
    let invalid = |message: String| Resolution {
        state: RequestState::DecisionNotApplied,
        reason: "invalid_value",
        text: outcome_text(request, "not applied", &message),
    };
    let stale = || Resolution {
        state: RequestState::SettingChanged,
        reason: "setting_changed",
        text: outcome_text(
            request,
            "not applied",
            "The setting, its rights or its scope changed while the card was open. Read it again and propose the change again.",
        ),
    };
    let binding_runtime = BindingRuntime::new(limits, cloud_configured, config);
    let Some(stored_basis) = settings_evidence::load_proposal_basis(&mut *conn, request).await?
    else {
        return Ok(invalid(
            "the proposal basis is unavailable; read the setting again".to_owned(),
        ));
    };
    if stored_basis.basis_hash != settings_evidence::hash_json(&stored_basis.basis.0) {
        return Ok(invalid(
            "the proposal basis is invalid; read the setting again".to_owned(),
        ));
    }
    let caller = Caller {
        owner_id: owner,
        conversation_id: parent,
        execution_id: Uuid::nil(),
        machine_id: Uuid::nil(),
        call_id: correlation,
    };
    let role = match owner_settings::current_role(&mut *conn, &caller).await {
        Ok(role) => role,
        Err(error) if error.code == ToolErrorCode::Internal => {
            return Err(sqlx::Error::Protocol(error.message).into());
        }
        Err(_) => return Ok(stale()),
    };
    if role.rights_fingerprint(owner, parent) != stored_basis.role_fingerprint {
        return Ok(stale());
    }
    let expected_binding = EvidenceBinding {
        kind: stored_basis.setting_kind.clone(),
        resource_id: stored_basis.resource_id,
        projection_hash: stored_basis.projection_hash.clone(),
        visible_revision: stored_basis.visible_revision,
        basis: stored_basis.basis.0.clone(),
        access_fingerprint: stored_basis.access_fingerprint.clone(),
    };
    let schedule_target = proposed_schedule_target(&proposal);
    if matches!(
        &proposal,
        SettingsProposal::CloudBudget(_) | SettingsProposal::CloudBlock(_)
    ) {
        sqlx::query("select 1 from cloud_budget where singleton for update")
            .execute(&mut *conn)
            .await?;
    }
    let revalidation = revalidate_live_binding_live(
        conn,
        &caller,
        &role,
        &expected_binding,
        binding_runtime,
        native_pair,
    )
    .await?;
    if matches!(revalidation, Revalidation::Stale) {
        return Ok(stale());
    }
    if !crate::go_policy::request_permission_pin_valid_in_tx(conn, owner, request).await? {
        return Ok(invalid("go_permission_revoked".to_owned()));
    }
    if matches!(revalidation, Revalidation::ScheduleDependenciesChanged) {
        let blocked = match schedule_target.as_ref() {
            Some(target) => {
                owner_settings::schedule_target_currently_blocked(conn, owner, parent, target)
                    .await?
            }
            None => false,
        };
        if blocked {
            return Ok(invalid("target_blocked".to_owned()));
        }
        return Ok(stale());
    }
    let applied = match proposal {
        SettingsProposal::Routing { after, .. } => {
            sqlx::query("select id from owners where id=$1 for update")
                .bind(owner)
                .fetch_one(&mut *conn)
                .await?;
            if !matches!(
                revalidate_live_binding_live(
                    conn,
                    &caller,
                    &role,
                    &expected_binding,
                    binding_runtime,
                    native_pair,
                )
                .await?,
                Revalidation::Fresh
            ) {
                return Ok(stale());
            }
            if request_expired_in_tx(conn, request).await? {
                return Ok(expired_after_wait(request));
            }
            let revision = match routing::save_policy(conn, owner, after.as_ref(), Some(base)).await
            {
                Ok(revision) => revision,
                Err(routing::SavePolicyError::Conflict(current)) => return Ok(changed(current)),
                Err(routing::SavePolicyError::Invalid(message)) => return Ok(invalid(message)),
                Err(routing::SavePolicyError::Db(error)) => return Err(error.into()),
            };
            events::append(
                conn,
                NewEvent {
                    scope: Scope::Conversations { owner_id: owner },
                    kind: "routing_policy_changed",
                    conversation_id: None,
                    execution_id: None,
                    payload: json!({"revision": revision}),
                    correlation_id: correlation,
                },
            )
            .await?;
            "the routing policy was updated"
        }
        SettingsProposal::Whitelist { after, .. } => {
            sqlx::query("select id from owners where id=$1 for update")
                .bind(owner)
                .fetch_one(&mut *conn)
                .await?;
            if !matches!(
                revalidate_live_binding_live(
                    conn,
                    &caller,
                    &role,
                    &expected_binding,
                    binding_runtime,
                    native_pair,
                )
                .await?,
                Revalidation::Fresh
            ) {
                return Ok(stale());
            }
            if request_expired_in_tx(conn, request).await? {
                return Ok(expired_after_wait(request));
            }
            match whitelist::replace(conn, owner, after.as_deref(), Some(base), correlation).await {
                Ok(_) => {}
                Err(whitelist::WhitelistError::Conflict(current)) => return Ok(changed(current)),
                Err(whitelist::WhitelistError::Invalid) => {
                    return Ok(invalid("the whitelist is invalid".to_owned()));
                }
                Err(whitelist::WhitelistError::Db(error)) => return Err(error.into()),
            }
            "the spawn whitelist was updated"
        }
        SettingsProposal::Preset {
            preset_id, after, ..
        } => {
            let locked: Option<i64> = sqlx::query_scalar(
                "select revision from instruction_presets
                  where owner_id=$1 and id=$2 and purpose=$3 and deleted_at is null
                  for update",
            )
            .bind(owner)
            .bind(preset_id)
            .bind(presets::PresetPurpose::Instructions.as_str())
            .fetch_optional(&mut *conn)
            .await?;
            if locked.is_some() {
                if !matches!(
                    revalidate_live_binding_live(
                        conn,
                        &caller,
                        &role,
                        &expected_binding,
                        binding_runtime,
                        native_pair,
                    )
                    .await?,
                    Revalidation::Fresh
                ) {
                    return Ok(stale());
                }
                if request_expired_in_tx(conn, request).await? {
                    return Ok(expired_after_wait(request));
                }
            }
            let update = presets::update_in_tx(
                conn,
                owner,
                preset_id,
                PresetPatch {
                    title: None,
                    description: None,
                    text: Some(after),
                    base_revision: base,
                },
                presets::Actor::Agent {
                    conversation_id: parent,
                },
                correlation,
                PresetPurpose::Instructions,
            )
            .await;
            match update {
                Ok(_) => {}
                Err(presets::PresetError::RevisionConflict { .. }) => {
                    return Ok(Resolution {
                        state: RequestState::SettingChanged,
                        reason: "setting_changed",
                        text: outcome_text(
                            request,
                            "not applied",
                            "The preset changed while the card was open. Read it again.",
                        ),
                    });
                }
                Err(error) => {
                    return Ok(Resolution {
                        state: RequestState::DecisionNotApplied,
                        reason: "invalid_value",
                        text: outcome_text(request, "not applied", &error.to_string()),
                    });
                }
            }
            "the instruction preset was updated"
        }
        SettingsProposal::ProviderBilling(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::ProviderBilling,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::LimitDisplay(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::LimitDisplay,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::LimitThresholds(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::LimitThresholds,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::OwnerReserve(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::OwnerReserve,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::Hibernate(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::Hibernate,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::PromptSuggestions(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::PromptSuggestions,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::AgentReminders(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::AgentReminders,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::ClaudeAutoMemory(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::ClaudeAutoMemory,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::DictationTerms(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::DictationTerms,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::Snippet(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::Snippet,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::Schedule(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::Schedule,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::CloudBudget(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::CloudBudget,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::OpencodeCatalog {
            machine_id, after, ..
        } => {
            // Тот же замок строки машины, что у проверки ревизии параллельного решения.
            let owned: Option<(Uuid, String)> = sqlx::query_as(
                "select id,name from machines where id=$1 and owner_id=$2 for update",
            )
            .bind(machine_id)
            .bind(owner)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((_, live_name)) = owned else {
                return Ok(invalid("the machine no longer exists".to_owned()));
            };
            // Строка каталога может ждать чужой прямой писатель; берём её до сверки basis.
            let _: Option<sqlx::types::Json<OpenCodeSetting>> = sqlx::query_scalar(
                "select setting from machine_opencode_catalog where machine_id=$1 for update",
            )
            .bind(machine_id)
            .fetch_optional(&mut *conn)
            .await?;
            if !matches!(
                revalidate_live_binding_live(
                    conn,
                    &caller,
                    &role,
                    &expected_binding,
                    binding_runtime,
                    native_pair,
                )
                .await?,
                Revalidation::Fresh
            ) {
                return Ok(stale());
            }
            let raw_setting = opencode_catalog::load(conn, machine_id).await?;
            let raw_value = serde_json::to_value(&raw_setting).unwrap_or(Value::Null);
            let (projected_setting, live_hidden) = project_opencode_setting(raw_setting.as_ref());
            let current = opencode_catalog::revision(projected_setting.as_ref());
            let stored = &stored_basis;
            let live_matches = stored.setting_kind == "opencode"
                && stored.resource_id == Some(machine_id)
                && stored.basis.0["raw_setting"] == raw_value
                && stored.basis.0["machine_name"] == json!(live_name)
                && stored.basis.0["raw_setting_incomplete"] == json!(live_hidden)
                && !live_hidden
                && stored.visible_revision == current
                && current == base;
            if !live_matches {
                return Ok(changed(current));
            }
            let after = match after.map(OpenCodeSetting::canonical).transpose() {
                Ok(after) => after,
                Err(field) => return Ok(invalid(format!("opencode_catalog_invalid: {field}"))),
            };
            if request_expired_in_tx(conn, request).await? {
                return Ok(expired_after_wait(request));
            }
            opencode_catalog::save(conn, machine_id, after.as_ref()).await?;
            "the OpenCode models of the machine were updated"
        }
        SettingsProposal::CloudBlock(change) => {
            return apply_owner_setting(
                conn,
                owner,
                parent,
                limits,
                cloud_configured,
                config,
                registry,
                owner_settings::SettingId::CloudBlock,
                change,
                request,
                correlation,
            )
            .await;
        }
        SettingsProposal::GoNativePair(change) => {
            return apply_go_native_pair(conn, owner, parent, request, change, native_pair, limits)
                .await;
        }
        SettingsProposal::GoPermissions(change) => {
            return apply_go_permissions(conn, owner, parent, request, change, correlation, limits)
                .await;
        }
        SettingsProposal::GoRegistration(change) => {
            return apply_go_registration(
                conn,
                owner,
                parent,
                request,
                change,
                native_pair,
                limits,
            )
            .await;
        }
        SettingsProposal::GoLegacyConversion(change) => {
            return apply_go_legacy_conversion(
                conn,
                owner,
                parent,
                request,
                change,
                native_pair,
                limits,
            )
            .await;
        }
    };
    Ok(Resolution {
        state: RequestState::DecisionApplied,
        reason: "allowed",
        text: outcome_text(request, "allowed", applied),
    })
}

async fn apply_go_native_pair(
    conn: &mut PgConnection,
    owner: Uuid,
    parent: Uuid,
    request: Uuid,
    change: owner_settings::SettingChange,
    native_pair: go_pair::NativePairRuntime<'_>,
    limits: &crate::config::LimitsConfig,
) -> Result<Resolution, SubmitError> {
    let stale = || {
        Ok(Resolution {
            state: RequestState::SettingChanged,
            reason: "setting_changed",
            text: outcome_text(
                request,
                "not applied",
                "The Go native pair or its evidence changed while the card was open. Read it again and propose the change again.",
            ),
        })
    };
    let invalid = |message: &str| {
        Ok(Resolution {
            state: RequestState::DecisionNotApplied,
            reason: "invalid_value",
            text: outcome_text(request, "not applied", message),
        })
    };
    let Some(stored_basis) = settings_evidence::load_proposal_basis(&mut *conn, request).await?
    else {
        return invalid("the proposal basis is unavailable; read the setting again");
    };
    if stored_basis.basis_hash != settings_evidence::hash_json(&stored_basis.basis.0)
        || stored_basis.setting_kind != go_pair::KIND
    {
        return invalid("the proposal basis is invalid; read the setting again");
    }
    let expected = EvidenceBinding {
        kind: stored_basis.setting_kind.clone(),
        resource_id: stored_basis.resource_id,
        projection_hash: stored_basis.projection_hash.clone(),
        visible_revision: stored_basis.visible_revision,
        basis: stored_basis.basis.0.clone(),
        access_fingerprint: stored_basis.access_fingerprint.clone(),
    };
    let action = match go_pair::action_from_basis(&expected.basis) {
        Ok(action) => action,
        Err(()) => return invalid("the proposal basis is invalid; read the setting again"),
    };
    let expected_after_matches = match action {
        None => change.after == go_pair::after_projection(&change.before),
        Some(action) => go_pair::after_projection_for_action(&change.before, action)
            .is_some_and(|after| change.after == after),
    };
    if change.snippet_id.is_some()
        || change.schedule_id.is_some()
        || change.base_revision != expected.visible_revision
        || change.before != expected.basis["projection"]
        || !expected_after_matches
    {
        return invalid("the proposal does not match the pinned native pair");
    }
    let (pin_selector, pin_restore) = if action.is_some() {
        let Some(pin) = go_pair::action_pin_from_basis(&expected.basis) else {
            return invalid("the proposal basis is invalid; read the setting again");
        };
        (pin.selector, pin.restore_generation)
    } else {
        let Some(pin) = go_pair::pin_from_basis(&expected.basis) else {
            return invalid("the proposal basis is invalid; read the setting again");
        };
        (pin.selector, pin.restore_generation)
    };
    let Some(registry) = native_pair.registry else {
        return stale();
    };
    if !native_pair.gate_enabled || !registry.schedule_release.go_native_execution() {
        return stale();
    }
    let Some(restore) = go_pair::current_restore_generation(&mut *conn).await? else {
        return stale();
    };
    if restore != pin_restore
        || native_pair
            .restore_generation
            .is_some_and(|current| current != restore)
    {
        return stale();
    }
    let caller = Caller {
        owner_id: owner,
        conversation_id: parent,
        execution_id: Uuid::nil(),
        machine_id: Uuid::nil(),
        call_id: Uuid::now_v7(),
    };
    let role = match owner_settings::current_role(&mut *conn, &caller).await {
        Ok(role) => role,
        Err(error) if error.code == ToolErrorCode::Internal => {
            return Err(sqlx::Error::Protocol(error.message).into());
        }
        Err(_) => return stale(),
    };
    if !role.can_propose
        || role.rights_fingerprint(owner, parent) != stored_basis.role_fingerprint
        || !settings_evidence::dependencies_live_match(&mut *conn, &expected.basis).await?
    {
        return stale();
    }
    let selector = crate::go_native_approval::owner::NativePairSelector {
        machine_id: pin_selector.machine_id,
        harness: &pin_selector.harness,
        profile: &pin_selector.profile,
        usage_source: &pin_selector.usage_source,
    };
    enum PreparedWrite {
        Confirm(Box<crate::go_native_approval::Preview>),
        Action(crate::go_native_approval::owner::GoNativePairDecision),
    }
    let prepared = match action {
        None => {
            match crate::go_native_approval::owner::prepare_confirm_in_tx(
                &mut *conn, registry, owner, restore, limits, &selector,
            )
            .await
            {
                Ok(Some(prepared)) => {
                    if !go_pair::verify_snapshot_binding(&prepared.snapshot, &expected, owner) {
                        return stale();
                    }
                    PreparedWrite::Confirm(Box::new(prepared.preview))
                }
                Ok(None) => return stale(),
                Err(crate::go_native_approval::ApprovalError::Db(error)) => {
                    return Err(error.into());
                }
            }
        }
        Some(action) => {
            match crate::go_native_approval::owner::prepare_action_in_tx(
                &mut *conn,
                registry,
                owner,
                restore,
                limits,
                &selector,
                action.owner_action(),
            )
            .await
            {
                Ok(Some(prepared)) => {
                    if !go_pair::verify_action_binding(&prepared.snapshot, &expected, owner, action)
                    {
                        return stale();
                    }
                    let Some(revision) =
                        go_pair::action_decision_revision(&prepared.snapshot, action)
                    else {
                        return stale();
                    };
                    PreparedWrite::Action(crate::go_native_approval::owner::GoNativePairDecision {
                        action: action.owner_action(),
                        revision,
                    })
                }
                Ok(None) => return stale(),
                Err(crate::go_native_approval::ApprovalError::Db(error)) => {
                    return Err(error.into());
                }
            }
        }
    };
    let role_after = match owner_settings::current_role(&mut *conn, &caller).await {
        Ok(role) => role,
        Err(error) if error.code == ToolErrorCode::Internal => {
            return Err(sqlx::Error::Protocol(error.message).into());
        }
        Err(_) => return stale(),
    };
    if !role_after.can_propose
        || role_after.rights_fingerprint(owner, parent) != stored_basis.role_fingerprint
        || !settings_evidence::dependencies_live_match(&mut *conn, &expected.basis).await?
        || go_pair::current_restore_generation(&mut *conn).await? != Some(restore)
        || !native_pair.gate_enabled
        || !registry.schedule_release.go_native_execution()
    {
        return stale();
    }
    if request_expired_in_tx(conn, request).await? {
        return Ok(Resolution {
            state: RequestState::Expired,
            reason: "expired",
            text: outcome_text(
                request,
                "expired",
                "The 24-hour deadline passed before the change could be applied; nothing was changed.",
            ),
        });
    }
    // Точка сохранения только для записи подтверждения или действия: если срок
    // карточки истекает, пока защищённый писатель ждёт замки и вносит изменение,
    // откатываем нативное изменение и закрываем внешний запрос как просроченный.
    let mut savepoint = conn.begin().await?; // db::begin: savepoint
    enum WriterOutcome {
        ConfirmApplied,
        ConfirmRejected,
        ActionApplied,
        ActionRejected,
    }
    let outcome = match prepared {
        PreparedWrite::Confirm(preview) => {
            match crate::go_native_approval::owner::confirm_prepared_in_tx(
                &mut savepoint,
                registry,
                owner,
                preview.as_ref(),
                limits,
            )
            .await
            {
                Ok(crate::go_native_approval::Outcome::Applied(_))
                | Ok(crate::go_native_approval::Outcome::Replay(_)) => {
                    WriterOutcome::ConfirmApplied
                }
                Ok(crate::go_native_approval::Outcome::Rejected) => WriterOutcome::ConfirmRejected,
                Err(crate::go_native_approval::ApprovalError::Db(error)) => {
                    savepoint.rollback().await?;
                    return Err(error.into());
                }
            }
        }
        PreparedWrite::Action(decision) => {
            match crate::go_native_approval::owner::decide_in_tx(
                &mut savepoint,
                registry,
                owner,
                restore,
                limits,
                &decision,
            )
            .await
            {
                Ok(true) => WriterOutcome::ActionApplied,
                Ok(false) => WriterOutcome::ActionRejected,
                Err(crate::go_native_approval::ApprovalError::Db(error)) => {
                    savepoint.rollback().await?;
                    return Err(error.into());
                }
            }
        }
    };
    let expired_after_write = match request_expired_in_tx(&mut savepoint, request).await {
        Ok(expired) => expired,
        Err(error) => {
            savepoint.rollback().await?;
            return Err(error.into());
        }
    };
    if expired_after_write {
        savepoint.rollback().await?;
        return Ok(Resolution {
            state: RequestState::Expired,
            reason: "expired",
            text: outcome_text(
                request,
                "expired",
                "The 24-hour deadline passed before the change could be applied; nothing was changed.",
            ),
        });
    }
    match outcome {
        WriterOutcome::ConfirmApplied => {
            savepoint.commit().await?;
            Ok(Resolution {
                state: RequestState::DecisionApplied,
                reason: "allowed",
                text: outcome_text(
                    request,
                    "allowed",
                    "the native Go pair was linked for the owner's chats; no Auto or delegate grants were added, and a fresh measurement is still required before paid turns.",
                ),
            })
        }
        WriterOutcome::ActionApplied => {
            savepoint.commit().await?;
            Ok(Resolution {
                state: RequestState::DecisionApplied,
                reason: "allowed",
                text: outcome_text(
                    request,
                    "allowed",
                    "the requested native Go pair permission was updated; no unrelated permissions changed, and a fresh measurement is still required before paid turns.",
                ),
            })
        }
        WriterOutcome::ConfirmRejected | WriterOutcome::ActionRejected => {
            savepoint.rollback().await?;
            stale()
        }
    }
}

async fn apply_go_legacy_conversion(
    conn: &mut PgConnection,
    owner: Uuid,
    parent: Uuid,
    request: Uuid,
    change: owner_settings::SettingChange,
    runtime: go_pair::NativePairRuntime<'_>,
    limits: &crate::config::LimitsConfig,
) -> Result<Resolution, SubmitError> {
    let stale = || {
        Ok(Resolution {
            state: RequestState::SettingChanged,
            reason: "setting_changed",
            text: outcome_text(
                request,
                "not applied",
                "The Go legacy conversion evidence, scope or access changed while the card was open. Read it again and propose the change again.",
            ),
        })
    };
    let invalid = |message: &str| {
        Ok(Resolution {
            state: RequestState::DecisionNotApplied,
            reason: "invalid_value",
            text: outcome_text(request, "not applied", message),
        })
    };
    let Some(stored_basis) = settings_evidence::load_proposal_basis(&mut *conn, request).await?
    else {
        return invalid("the proposal basis is unavailable; read the setting again");
    };
    if stored_basis.basis_hash != settings_evidence::hash_json(&stored_basis.basis.0)
        || stored_basis.setting_kind != go_legacy_conversion::KIND
    {
        return invalid("the proposal basis is invalid; read the setting again");
    }
    let expected = EvidenceBinding {
        kind: stored_basis.setting_kind.clone(),
        resource_id: stored_basis.resource_id,
        projection_hash: stored_basis.projection_hash.clone(),
        visible_revision: stored_basis.visible_revision,
        basis: stored_basis.basis.0.clone(),
        access_fingerprint: stored_basis.access_fingerprint.clone(),
    };
    if !go_legacy_conversion::change_matches(&change, &expected) {
        return invalid("the proposal does not match the pinned legacy conversion");
    }
    let Some(pin) = go_legacy_conversion::pin_from_basis(&expected.basis) else {
        return invalid("the proposal basis is invalid; read the setting again");
    };
    let Some(registry) = runtime.registry else {
        return stale();
    };
    if !runtime.direct_poll || !registry.go_direct_poll() {
        return stale();
    }
    let Some(restore) = go_pair::current_restore_generation(&mut *conn).await? else {
        return stale();
    };
    if restore != pin.restore_generation
        || runtime
            .restore_generation
            .is_some_and(|current| current != restore)
    {
        return stale();
    }
    let caller = Caller {
        owner_id: owner,
        conversation_id: parent,
        execution_id: Uuid::nil(),
        machine_id: Uuid::nil(),
        call_id: Uuid::now_v7(),
    };
    let role = match owner_settings::current_role(&mut *conn, &caller).await {
        Ok(role) => role,
        Err(error) if error.code == ToolErrorCode::Internal => {
            return Err(sqlx::Error::Protocol(error.message).into());
        }
        Err(_) => return stale(),
    };
    if !role.can_propose
        || role.rights_fingerprint(owner, parent) != stored_basis.role_fingerprint
        || !settings_evidence::dependencies_live_match(&mut *conn, &expected.basis).await?
        || !go_legacy_conversion::revalidate(&mut *conn, &caller, &role, &expected, runtime, limits)
            .await?
    {
        return stale();
    }
    if request_expired_in_tx(conn, request).await? {
        return Ok(expired_after_wait(request));
    }
    let native_gate = runtime.gate_enabled && registry.schedule_release.go_native_execution();
    let native = native_gate.then_some((registry, restore));
    let body = go_legacy_conversion::confirmation_body(&pin);
    let mut savepoint = conn.begin().await?; // db::begin: savepoint
    let writer =
        crate::go_sources::register_in_tx(&mut savepoint, owner, &body, limits, native).await;
    match writer {
        Ok(()) => {}
        Err(crate::go_sources::GoSourcesError::Db(error)) => {
            savepoint.rollback().await?;
            return Err(error.into());
        }
        Err(
            crate::go_sources::GoSourcesError::Stale(_)
            | crate::go_sources::GoSourcesError::Conflict(_),
        ) => {
            savepoint.rollback().await?;
            return stale();
        }
        Err(crate::go_sources::GoSourcesError::Invalid(reason)) => {
            savepoint.rollback().await?;
            return invalid(&format!("go_legacy_conversion_invalid: {reason}"));
        }
        Err(_) => {
            savepoint.rollback().await?;
            return invalid("go_legacy_conversion_failed");
        }
    }
    let role_after = match owner_settings::current_role(&mut savepoint, &caller).await {
        Ok(role) => role,
        Err(error) if error.code == ToolErrorCode::Internal => {
            savepoint.rollback().await?;
            return Err(sqlx::Error::Protocol(error.message).into());
        }
        Err(_) => {
            savepoint.rollback().await?;
            return stale();
        }
    };
    let applied_ok =
        match go_legacy_conversion::verify_applied_in_tx(&mut savepoint, owner, &expected, &pin)
            .await
        {
            Ok(value) => value,
            Err(error) => {
                savepoint.rollback().await?;
                return Err(error.into());
            }
        };
    let restore_after = match go_pair::current_restore_generation(&mut savepoint).await {
        Ok(value) => value,
        Err(error) => {
            savepoint.rollback().await?;
            return Err(error.into());
        }
    };
    if !role_after.can_propose
        || role_after.rights_fingerprint(owner, parent) != stored_basis.role_fingerprint
        || !applied_ok
        || restore_after != Some(restore)
        || !runtime.direct_poll
        || !registry.go_direct_poll()
        || runtime
            .restore_generation
            .is_some_and(|current| current != restore)
    {
        savepoint.rollback().await?;
        return stale();
    }
    let expired_after_write = match request_expired_in_tx(&mut savepoint, request).await {
        Ok(expired) => expired,
        Err(error) => {
            savepoint.rollback().await?;
            return Err(error.into());
        }
    };
    if expired_after_write {
        savepoint.rollback().await?;
        return Ok(expired_after_wait(request));
    }
    savepoint.commit().await?;
    Ok(Resolution {
        state: RequestState::DecisionApplied,
        reason: "allowed",
        text: outcome_text(
            request,
            "allowed",
            "the legacy Go pair was converted to a named pair; enabled schedules targeting it were suspended, applicable free blocks were carried over, and a transition reading was published. No Auto, delegates, native approval, legacy poller shutdown, measurement start or paid readiness were granted.",
        ),
    })
}

async fn apply_go_permissions(
    conn: &mut PgConnection,
    owner: Uuid,
    parent: Uuid,
    request: Uuid,
    change: owner_settings::SettingChange,
    correlation: Uuid,
    limits: &crate::config::LimitsConfig,
) -> Result<Resolution, SubmitError> {
    let stale = || {
        Ok(Resolution {
            state: RequestState::SettingChanged,
            reason: "setting_changed",
            text: outcome_text(
                request,
                "not applied",
                "The managed Go permissions, their account scope or access changed while the card was open. Read it again and propose the change again.",
            ),
        })
    };
    let invalid = |message: &str| {
        Ok(Resolution {
            state: RequestState::DecisionNotApplied,
            reason: "invalid_value",
            text: outcome_text(request, "not applied", message),
        })
    };
    let Some(stored_basis) = settings_evidence::load_proposal_basis(&mut *conn, request).await?
    else {
        return invalid("the proposal basis is unavailable; read the setting again");
    };
    if stored_basis.basis_hash != settings_evidence::hash_json(&stored_basis.basis.0)
        || stored_basis.setting_kind != go_permissions::KIND
    {
        return invalid("the proposal basis is invalid; read the setting again");
    }
    let expected = EvidenceBinding {
        kind: stored_basis.setting_kind.clone(),
        resource_id: stored_basis.resource_id,
        projection_hash: stored_basis.projection_hash.clone(),
        visible_revision: stored_basis.visible_revision,
        basis: stored_basis.basis.0.clone(),
        access_fingerprint: stored_basis.access_fingerprint.clone(),
    };
    let Some(pin) = go_permissions::pin_from_basis(&expected.basis) else {
        return invalid("the proposal basis is invalid; read the setting again");
    };
    // Сначала берём общие замки писателя в его порядке (владелец, затем пара),
    // и только под ними повторно сверяем права, область и зависимости.
    go_permissions::lock_writer_locks(&mut *conn, owner, &pin.account).await?;
    let Some(restore) = go_pair::current_restore_generation(&mut *conn).await? else {
        return stale();
    };
    if restore != pin.restore_generation {
        return stale();
    }
    let caller = Caller {
        owner_id: owner,
        conversation_id: parent,
        execution_id: Uuid::nil(),
        machine_id: Uuid::nil(),
        call_id: Uuid::now_v7(),
    };
    let role = match owner_settings::current_role(&mut *conn, &caller).await {
        Ok(role) => role,
        Err(error) if error.code == ToolErrorCode::Internal => {
            return Err(sqlx::Error::Protocol(error.message).into());
        }
        Err(_) => return stale(),
    };
    if !role.can_propose
        || role.rights_fingerprint(owner, parent) != stored_basis.role_fingerprint
        || !go_permissions::revalidate(&mut *conn, &caller, &role, &expected, limits).await?
    {
        return stale();
    }
    let facts =
        match go_permissions::facts_in_tx(&mut *conn, owner, parent, &role, &pin.account, limits)
            .await
        {
            Ok(Some(facts)) => facts,
            Ok(None) => return stale(),
            Err(crate::go_sources::GoSourcesError::Db(error)) => return Err(error.into()),
            Err(_) => return stale(),
        };
    if facts.permission_revision != pin.permission_revision
        || go_permissions::scope_hash(&facts) != pin.scope_hash
        || go_permissions::identity_hash(&facts) != pin.identity_hash
    {
        return stale();
    }
    if !go_permissions::change_matches(&change, &expected, &facts) {
        return invalid("the proposal does not match the pinned Go permissions");
    }
    let Some(patch) = go_permissions::patch_from_change(&change) else {
        return invalid("the proposal does not match the pinned Go permissions");
    };
    if request_expired_in_tx(conn, request).await? {
        return Ok(expired_after_wait(request));
    }
    let dependency_keys = go_permissions::dependency_keys_for_facts(owner, parent, &facts);
    let prewrite_dependencies =
        settings_evidence::dependency_snapshot(&mut *conn, &dependency_keys).await?;
    if settings_evidence::hash_json(&prewrite_dependencies) != pin.dependencies_hash {
        return stale();
    }
    let (auto_after, delegates_after) = match patch.toggle {
        go_permissions::PermissionToggle::AutoEnabled => (patch.value, facts.delegates_allowed),
        go_permissions::PermissionToggle::DelegatesAllowed => (facts.auto_enabled, patch.value),
    };
    let revoke_auto = facts.auto_enabled && !auto_after;
    let revoke_delegates = facts.delegates_allowed && !delegates_after;
    let expected_auto_epoch = facts.auto_epoch + i64::from(revoke_auto);
    let expected_delegate_epoch = facts.delegate_epoch + i64::from(revoke_delegates);
    let pinned_scope = facts.scope.clone();
    let pinned_identity = facts.identity.clone();
    let body = crate::go_sources::GoAccountPermissionsBody {
        auto_enabled: auto_after,
        delegates_allowed: delegates_after,
        base_revision: facts.permission_revision,
    };
    let mut savepoint = conn.begin().await?; // db::begin: savepoint
    if let Err(error) = go_permissions::set_writer_flag(&mut savepoint, true).await {
        savepoint.rollback().await?;
        return Err(error.into());
    }
    let saved = match crate::go_sources::save_permissions_in_tx(
        &mut savepoint,
        owner,
        &pin.account,
        &body,
        Utc::now(),
        correlation,
    )
    .await
    {
        Ok(saved) => saved,
        Err(crate::go_sources::GoSourcesError::Db(error)) => {
            let _ = go_permissions::set_writer_flag(&mut savepoint, false).await;
            savepoint.rollback().await?;
            return Err(error.into());
        }
        Err(crate::go_sources::GoSourcesError::RevisionConflict(_)) => {
            let _ = go_permissions::set_writer_flag(&mut savepoint, false).await;
            savepoint.rollback().await?;
            return stale();
        }
        Err(_) => {
            let _ = go_permissions::set_writer_flag(&mut savepoint, false).await;
            savepoint.rollback().await?;
            return stale();
        }
    };
    if let Err(error) = go_permissions::set_writer_flag(&mut savepoint, false).await {
        savepoint.rollback().await?;
        return Err(error.into());
    }
    let expired_after_write = request_expired_in_tx(&mut savepoint, request).await?;
    if expired_after_write {
        savepoint.rollback().await?;
        return Ok(expired_after_wait(request));
    }
    if saved.auto_enabled != auto_after
        || saved.delegates_allowed != delegates_after
        || saved.revision != facts.permission_revision + 1
    {
        savepoint.rollback().await?;
        return stale();
    }
    let (auto_epoch_after, delegate_epoch_after) =
        crate::go_policy::load_permission_epochs_in_tx(&mut savepoint, owner, &pin.account).await?;
    if auto_epoch_after != expected_auto_epoch || delegate_epoch_after != expected_delegate_epoch {
        savepoint.rollback().await?;
        return stale();
    }
    let role_after = match owner_settings::current_role(&mut savepoint, &caller).await {
        Ok(role) => role,
        Err(error) if error.code == ToolErrorCode::Internal => {
            savepoint.rollback().await?;
            return Err(sqlx::Error::Protocol(error.message).into());
        }
        Err(_) => {
            savepoint.rollback().await?;
            return stale();
        }
    };
    let current_dependencies =
        settings_evidence::dependency_snapshot(&mut savepoint, &dependency_keys).await?;
    let deps_ok = current_dependencies == prewrite_dependencies;
    let restore_after = go_pair::current_restore_generation(&mut savepoint).await?;
    if !role_after.can_propose
        || role_after.rights_fingerprint(owner, parent) != stored_basis.role_fingerprint
        || !deps_ok
        || restore_after != Some(restore)
    {
        savepoint.rollback().await?;
        return stale();
    }
    let current_facts = match go_permissions::facts_in_tx(
        &mut savepoint,
        owner,
        parent,
        &role_after,
        &pin.account,
        limits,
    )
    .await
    {
        Ok(Some(facts)) => facts,
        Ok(None) => {
            savepoint.rollback().await?;
            return stale();
        }
        Err(crate::go_sources::GoSourcesError::Db(error)) => {
            savepoint.rollback().await?;
            return Err(error.into());
        }
        Err(_) => {
            savepoint.rollback().await?;
            return stale();
        }
    };
    if !current_facts.incomplete.is_empty()
        || current_facts.auto_enabled != auto_after
        || current_facts.delegates_allowed != delegates_after
        || current_facts.permission_revision != facts.permission_revision + 1
        || current_facts.auto_epoch != expected_auto_epoch
        || current_facts.delegate_epoch != expected_delegate_epoch
        || current_facts.identity != pinned_identity
        || !go_permissions::scope_after_write_matches(
            &pinned_scope,
            &current_facts.scope,
            revoke_auto,
            revoke_delegates,
        )
    {
        savepoint.rollback().await?;
        return stale();
    }
    if request_expired_in_tx(&mut savepoint, request).await? {
        savepoint.rollback().await?;
        return Ok(expired_after_wait(request));
    }
    savepoint.commit().await?;
    Ok(Resolution {
        state: RequestState::DecisionApplied,
        reason: "allowed",
        text: outcome_text(
            request,
            "allowed",
            &format!(
                "the managed Go permissions for {} were updated: auto_enabled={}, delegates_allowed={}. Already issued or running work was not stopped; native profile grants and paid readiness are unchanged.",
                pin.account, auto_after, delegates_after
            ),
        ),
    })
}

async fn apply_go_registration(
    conn: &mut PgConnection,
    owner: Uuid,
    parent: Uuid,
    request: Uuid,
    change: owner_settings::SettingChange,
    runtime: go_pair::NativePairRuntime<'_>,
    limits: &crate::config::LimitsConfig,
) -> Result<Resolution, SubmitError> {
    let stale = || {
        Ok(Resolution {
            state: RequestState::SettingChanged,
            reason: "setting_changed",
            text: outcome_text(
                request,
                "not applied",
                "The Go fresh registration evidence changed while the card was open. Read it again and propose the change again.",
            ),
        })
    };
    let invalid = |message: &str| {
        Ok(Resolution {
            state: RequestState::DecisionNotApplied,
            reason: "invalid_value",
            text: outcome_text(request, "not applied", message),
        })
    };
    let Some(stored_basis) = settings_evidence::load_proposal_basis(&mut *conn, request).await?
    else {
        return invalid("the proposal basis is unavailable; read the setting again");
    };
    if stored_basis.basis_hash != settings_evidence::hash_json(&stored_basis.basis.0)
        || stored_basis.setting_kind != go_registration::KIND
    {
        return invalid("the proposal basis is invalid; read the setting again");
    }
    let expected = EvidenceBinding {
        kind: stored_basis.setting_kind.clone(),
        resource_id: stored_basis.resource_id,
        projection_hash: stored_basis.projection_hash.clone(),
        visible_revision: stored_basis.visible_revision,
        basis: stored_basis.basis.0.clone(),
        access_fingerprint: stored_basis.access_fingerprint.clone(),
    };
    if !go_registration::change_matches(&change, &expected) {
        return invalid("the proposal does not match the pinned fresh registration");
    }
    let Some(pin) = go_registration::pin_from_basis(&expected.basis) else {
        return invalid("the proposal basis is invalid; read the setting again");
    };
    let Some(registry) = runtime.registry else {
        return stale();
    };
    if !runtime.direct_poll || !registry.go_direct_poll() {
        return stale();
    }
    let Some(restore) = go_pair::current_restore_generation(&mut *conn).await? else {
        return stale();
    };
    if restore != pin.restore_generation
        || runtime
            .restore_generation
            .is_some_and(|current| current != restore)
    {
        return stale();
    }
    let caller = Caller {
        owner_id: owner,
        conversation_id: parent,
        execution_id: Uuid::nil(),
        machine_id: Uuid::nil(),
        call_id: Uuid::now_v7(),
    };
    let role = match owner_settings::current_role(&mut *conn, &caller).await {
        Ok(role) => role,
        Err(error) if error.code == ToolErrorCode::Internal => {
            return Err(sqlx::Error::Protocol(error.message).into());
        }
        Err(_) => return stale(),
    };
    if !role.can_propose
        || role.rights_fingerprint(owner, parent) != stored_basis.role_fingerprint
        || !settings_evidence::dependencies_live_match(&mut *conn, &expected.basis).await?
        || !go_registration::revalidate(&mut *conn, &caller, &role, &expected, runtime, limits)
            .await?
    {
        return stale();
    }
    if request_expired_in_tx(conn, request).await? {
        return Ok(expired_after_wait(request));
    }
    let native_gate = runtime.gate_enabled && registry.schedule_release.go_native_execution();
    let native = native_gate.then_some((registry, restore));
    let body = go_registration::confirmation_body(&pin);
    let mut savepoint = conn.begin().await?; // db::begin: savepoint
    let writer =
        crate::go_sources::register_in_tx(&mut savepoint, owner, &body, limits, native).await;
    match writer {
        Ok(()) => {}
        Err(crate::go_sources::GoSourcesError::Db(error)) => {
            savepoint.rollback().await?;
            return Err(error.into());
        }
        Err(
            crate::go_sources::GoSourcesError::Stale(_)
            | crate::go_sources::GoSourcesError::Conflict(_),
        ) => {
            savepoint.rollback().await?;
            return stale();
        }
        Err(crate::go_sources::GoSourcesError::Invalid(reason)) => {
            savepoint.rollback().await?;
            return invalid(&format!("go_registration_invalid: {reason}"));
        }
        Err(_) => {
            savepoint.rollback().await?;
            return invalid("go_registration_failed");
        }
    }
    let role_after = match owner_settings::current_role(&mut savepoint, &caller).await {
        Ok(role) => role,
        Err(error) if error.code == ToolErrorCode::Internal => {
            savepoint.rollback().await?;
            return Err(sqlx::Error::Protocol(error.message).into());
        }
        Err(_) => {
            savepoint.rollback().await?;
            return stale();
        }
    };
    let dependencies_ok =
        match settings_evidence::dependencies_live_match(&mut savepoint, &expected.basis).await {
            Ok(value) => value,
            Err(error) => {
                savepoint.rollback().await?;
                return Err(error.into());
            }
        };
    let restore_after = match go_pair::current_restore_generation(&mut savepoint).await {
        Ok(value) => value,
        Err(error) => {
            savepoint.rollback().await?;
            return Err(error.into());
        }
    };
    if !role_after.can_propose
        || role_after.rights_fingerprint(owner, parent) != stored_basis.role_fingerprint
        || !dependencies_ok
        || restore_after != Some(restore)
        || !runtime.direct_poll
        || !registry.go_direct_poll()
        || runtime
            .restore_generation
            .is_some_and(|current| current != restore)
    {
        savepoint.rollback().await?;
        return stale();
    }
    let expired_after_write = match request_expired_in_tx(&mut savepoint, request).await {
        Ok(expired) => expired,
        Err(error) => {
            savepoint.rollback().await?;
            return Err(error.into());
        }
    };
    if expired_after_write {
        savepoint.rollback().await?;
        return Ok(expired_after_wait(request));
    }
    savepoint.commit().await?;
    Ok(Resolution {
        state: RequestState::DecisionApplied,
        reason: "allowed",
        text: outcome_text(
            request,
            "allowed",
            "the fresh Go pair was registered as a named pair; no Auto, delegates or native approval were granted, and a fresh named measurement is still required before paid turns.",
        ),
    })
}

/// Общий исход простой настройки: применение, устаревшая ревизия или отказ проверки.
#[allow(clippy::too_many_arguments)]
async fn apply_owner_setting(
    conn: &mut PgConnection,
    owner: Uuid,
    parent: Uuid,
    limits: &crate::config::LimitsConfig,
    cloud_configured: bool,
    config: &SessionToolsConfig,
    registry: Option<&crate::session::Registry>,
    id: owner_settings::SettingId,
    change: owner_settings::SettingChange,
    request: Uuid,
    correlation: Uuid,
) -> Result<Resolution, SubmitError> {
    let base = change.base_revision;
    Ok(
        match owner_settings::apply(
            conn,
            owner,
            limits,
            parent,
            cloud_configured,
            id,
            &change,
            request,
            correlation,
            config,
            registry,
        )
        .await?
        {
            owner_settings::Applied::Done => Resolution {
                state: RequestState::DecisionApplied,
                reason: "allowed",
                text: outcome_text(
                    request,
                    "allowed",
                    &format!("the {} setting was updated", id.as_str()),
                ),
            },
            owner_settings::Applied::SettingChanged { current } => Resolution {
                state: RequestState::SettingChanged,
                reason: "setting_changed",
                text: outcome_text(
                    request,
                    "not applied",
                    &format!(
                        "The setting changed while the card was open (base revision {base}, current {current}). Read it again and propose the change again."
                    ),
                ),
            },
            owner_settings::Applied::Expired => Resolution {
                state: RequestState::Expired,
                reason: "expired",
                text: outcome_text(
                    request,
                    "expired",
                    "The 24-hour deadline passed before the change could be applied; nothing was changed.",
                ),
            },
            owner_settings::Applied::Invalid(message) => Resolution {
                state: RequestState::DecisionNotApplied,
                reason: "invalid_value",
                text: outcome_text(request, "not applied", &message),
            },
        },
    )
}

/// Только ожидаемое состояние закрывается: открытый запрос ждёт своего срока.
async fn close_request_in_tx(
    conn: &mut PgConnection,
    parent: Uuid,
    request: Uuid,
    expected: RequestState,
    next: RequestState,
    reason: &str,
    correlation: Uuid,
) -> Result<bool, sqlx::Error> {
    send::lock_queue(conn, parent).await?;
    let row: Option<(RequestState, Uuid)> = sqlx::query_as(
        "select state,execution_id from requests where id=$1 and conversation_id=$2 for update",
    )
    .bind(request)
    .bind(parent)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((state, execution_id)) = row.filter(|(state, _)| *state == expected) else {
        return Ok(false);
    };
    let _ = state;
    sqlx::query("update requests set state=$2,updated_at=clock_timestamp() where id=$1")
        .bind(request)
        .bind(next.as_str())
        .execute(&mut *conn)
        .await?;
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation { id: parent },
            kind: "request_closed",
            conversation_id: Some(parent),
            execution_id: Some(execution_id),
            payload: json!({"request_id": request, "reason": reason}),
            correlation_id: correlation,
        },
    )
    .await?;
    Ok(true)
}

/// Корзина закрывает предложения разговора под уже взятой блокировкой очереди:
/// сообщение агенту не нужно — его сессию удалили вместе с карточкой.
pub(crate) async fn on_conversation_trashed_in_tx(
    conn: &mut PgConnection,
    conversation: Uuid,
    correlation: Uuid,
) -> Result<(), sqlx::Error> {
    let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "select id,execution_id from requests where conversation_id=$1
          and kind in ('settings_change','cloud_window','release_change') and state in ('open','decision_saved') for update",
    )
    .bind(conversation)
    .fetch_all(&mut *conn)
    .await?;
    for (id, execution_id) in rows {
        sqlx::query(
            "update requests set state='closed_without_decision',updated_at=clock_timestamp()
              where id=$1",
        )
        .bind(id)
        .execute(&mut *conn)
        .await?;
        events::append(
            conn,
            NewEvent {
                scope: Scope::Conversation { id: conversation },
                kind: "request_closed",
                conversation_id: Some(conversation),
                execution_id: Some(execution_id),
                payload: json!({"request_id": id, "reason": "conversation_trashed"}),
                correlation_id: correlation,
            },
        )
        .await?;
    }
    Ok(())
}

/// Решение владельца: применить с проверкой ревизии или закрыть отказом, затем уведомить.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_job(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    parent: Uuid,
    now: DateTime<Utc>,
    correlation: Uuid,
    limits: &crate::config::LimitsConfig,
    cloud_configured: bool,
    config: Option<&SessionToolsConfig>,
    registry: Option<&crate::session::Registry>,
) -> Result<JobOutcome, SubmitError> {
    let fallback = SessionToolsConfig::default();
    let config = config.unwrap_or(&fallback);
    let Ok(ChangeJob { request_id }) = serde_json::from_value(job.payload.clone()) else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    let lock_target = settings_request_lock_target(conn, job.owner_id, parent, request_id).await?;
    let prelocked_schedule = lock_target
        .as_ref()
        .and_then(|(kind, schedule)| (kind.as_str() == "settings_change").then_some(*schedule))
        .flatten();
    if let Some(schedule_id) = prelocked_schedule {
        lock_schedule_row_in_tx(conn, job.owner_id, schedule_id).await?;
    }
    crate::conversations::lock_owner(conn, job.owner_id).await?;
    let reserve_change: bool = sqlx::query_scalar(
        "select exists(
            select 1 from requests
             where id=$1 and conversation_id=$2 and kind='settings_change'
               and state='decision_saved'
               and request_payload->>'setting'='owner_reserve')",
    )
    .bind(request_id)
    .bind(parent)
    .fetch_one(&mut *conn)
    .await?;
    if reserve_change {
        // Строки пар резерва и per-pair advisory раньше очереди: решение владельца
        // о резерве не ждёт их под ней и не пропускает первое наблюдение.
        crate::crunch::prelock_owner_reserve_providers_in_tx(conn, job.owner_id).await?;
    }
    // Тот же порядок, что у HTTP-решения: очередь, затем строка запроса.
    send::lock_queue(conn, parent).await?;
    let row: Option<(RequestState, Value, Option<Value>)> = sqlx::query_as(
        "select state,request_payload,decision_payload from requests
          where id=$1 and conversation_id=$2 and kind='settings_change' for update",
    )
    .bind(request_id)
    .bind(parent)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((RequestState::DecisionSaved, payload, decision)) = row else {
        return Ok(JobOutcome::Done(json!({"skipped": true})));
    };
    let trashed: bool =
        sqlx::query_scalar("select trashed_at is not null from conversations where id=$1")
            .bind(parent)
            .fetch_one(&mut *conn)
            .await?;
    if trashed {
        return Ok(JobOutcome::Done(json!({"skipped": true})));
    }
    let consent_rejection = settings_evidence::consent_rejection(&mut *conn, request_id).await?;
    let expired = request_expired_in_tx(conn, request_id).await?;
    let Ok(proposal) = serde_json::from_value::<SettingsProposal>(payload) else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    let proposal_schedule = match &proposal {
        SettingsProposal::Schedule(change) => change.schedule_id,
        _ => None,
    };
    if proposal_schedule != prelocked_schedule {
        // Payload изменился между неавторизующим просмотром и замком запроса:
        // повтор заново возьмёт строку в установленном порядке.
        return Ok(JobOutcome::Retry {
            at: now,
            poll: false,
        });
    }
    let resolution = if let Some(reason) = consent_rejection {
        if reason == "expired" {
            Resolution {
                state: RequestState::Expired,
                reason: "expired",
                text: outcome_text(
                    request_id,
                    "expired",
                    "The 24-hour deadline passed before the decision could be applied; nothing was changed.",
                ),
            }
        } else if reason == "go_permission_revoked" {
            Resolution {
                state: RequestState::DecisionNotApplied,
                reason: "invalid_value",
                text: outcome_text(request_id, "not applied", "go_permission_revoked"),
            }
        } else if reason == "target_blocked" {
            Resolution {
                state: RequestState::DecisionNotApplied,
                reason: "invalid_value",
                text: outcome_text(request_id, "not applied", "target_blocked"),
            }
        } else {
            Resolution {
                state: RequestState::SettingChanged,
                reason: "setting_changed",
                text: outcome_text(
                    request_id,
                    "not applied",
                    "The setting, its rights or its scope changed before the owner's decision could be applied. Read it again and propose the change again.",
                ),
            }
        }
    } else if expired {
        Resolution {
            state: RequestState::Expired,
            reason: "expired",
            text: outcome_text(
                request_id,
                "expired",
                "The 24-hour deadline passed before the decision could be applied; nothing was changed.",
            ),
        }
    } else {
        match decision.and_then(|value| serde_json::from_value::<DecisionPayload>(value).ok()) {
            Some(DecisionPayload::Permission {
                behavior: PermissionBehavior::Deny,
                message,
            }) => {
                let remark = message
                    .filter(|text| !text.trim().is_empty())
                    .map_or(String::new(), |text| format!(" The owner said: {text}"));
                Resolution {
                    state: RequestState::Declined,
                    reason: "declined",
                    text: format!(
                        "[canterlot] The owner declined your settings_change request {request_id}. Nothing was changed.{remark}"
                    ),
                }
            }
            Some(DecisionPayload::Permission {
                behavior: PermissionBehavior::Allow,
                ..
            }) => {
                let native_pair = go_pair::NativePairRuntime {
                    registry,
                    gate_enabled: registry
                        .is_some_and(|registry| registry.schedule_release.go_native_execution()),
                    direct_poll: registry.is_some_and(|registry| registry.go_direct_poll()),
                    restore_generation: None,
                };
                match apply(
                    conn,
                    job.owner_id,
                    parent,
                    request_id,
                    proposal,
                    correlation,
                    limits,
                    cloud_configured,
                    config,
                    registry,
                    native_pair,
                )
                .await
                {
                    Ok(resolution) => resolution,
                    Err(SubmitError::Db(sqlx::Error::Protocol(message)))
                        if message.as_str() == crate::limit_settings::RESERVE_LOCK_BUSY =>
                    {
                        // Настройка откатилась внутри savepoint, запрос остался decision_saved.
                        return Ok(JobOutcome::Retry {
                            at: now,
                            poll: false,
                        });
                    }
                    Err(error) => return Err(error),
                }
            }
            _ => Resolution {
                state: RequestState::DecisionNotApplied,
                reason: "invalid_payload",
                text: outcome_text(request_id, "not applied", "The decision was malformed."),
            },
        }
    };
    close_request_in_tx(
        conn,
        parent,
        request_id,
        RequestState::DecisionSaved,
        resolution.state,
        resolution.reason,
        correlation,
    )
    .await?;
    subs::insert_job(
        conn,
        job.owner_id,
        parent,
        now,
        &note_job(request_id, &resolution),
    )
    .await?;
    Ok(JobOutcome::Done(
        json!({"request_id": request_id, "outcome": resolution.reason}),
    ))
}

/// Срок карточки истёк: решение не пришло, настройка не тронута.
pub(crate) async fn expire_job(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    parent: Uuid,
    correlation: Uuid,
) -> Result<JobOutcome, SubmitError> {
    let Ok(ChangeJob { request_id }) = serde_json::from_value(job.payload.clone()) else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    crate::conversations::lock_owner(conn, job.owner_id).await?;
    if !close_request_in_tx(
        conn,
        parent,
        request_id,
        RequestState::Open,
        RequestState::Expired,
        "expired",
        correlation,
    )
    .await?
    {
        return Ok(JobOutcome::Done(json!({"skipped": true})));
    }
    let resolution = Resolution {
        state: RequestState::Expired,
        reason: "expired",
        text: outcome_text(
            request_id,
            "expired",
            "The 24-hour deadline passed without an owner decision; nothing was changed.",
        ),
    };
    subs::insert_job(
        conn,
        job.owner_id,
        parent,
        Utc::now(),
        &note_job(request_id, &resolution),
    )
    .await?;
    Ok(JobOutcome::Done(
        json!({"request_id": request_id, "outcome": "expired"}),
    ))
}

/// Задание исчерпало попытки: карточку нельзя оставлять в `decision_saved`.
pub(crate) async fn abandon_in_tx(
    conn: &mut PgConnection,
    conversation: Uuid,
    payload: &Value,
    correlation: Uuid,
) -> Result<(), sqlx::Error> {
    let Ok(ChangeJob { request_id }) = serde_json::from_value(payload.clone()) else {
        return Ok(());
    };
    let owner: Uuid = sqlx::query_scalar("select owner_id from conversations where id=$1")
        .bind(conversation)
        .fetch_one(&mut *conn)
        .await?;
    let outcome = if close_request_in_tx(
        conn,
        conversation,
        request_id,
        RequestState::DecisionSaved,
        RequestState::DecisionNotApplied,
        "job_failed",
        correlation,
    )
    .await?
    {
        "not applied"
    } else if close_request_in_tx(
        conn,
        conversation,
        request_id,
        RequestState::Open,
        RequestState::Expired,
        "expired",
        correlation,
    )
    .await?
    {
        "expired"
    } else {
        return Ok(());
    };
    let resolution = Resolution {
        state: RequestState::DecisionNotApplied,
        reason: "job_failed",
        text: outcome_text(request_id, outcome, "The hub could not finish the change."),
    };
    subs::insert_job(
        conn,
        owner,
        conversation,
        Utc::now(),
        &note_job(request_id, &resolution),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::*;

    #[test]
    fn proposal_kind_and_revision_round_trip() {
        let proposal = SettingsProposal::Routing {
            before: None,
            after: Some(routing::Policy::default()),
            reason: "reason".into(),
            base_revision: 4,
        };
        let json = serde_json::to_value(&proposal).unwrap();
        assert_eq!(json["setting"], "routing");
        let back: SettingsProposal = serde_json::from_value(json).unwrap();
        assert_eq!(back, proposal);
        assert_eq!(back.base_revision(), 4);
    }

    #[test]
    fn request_kind_and_states_round_trip() {
        assert_eq!(RequestKind::SettingsChange.as_str(), "settings_change");
        assert_eq!(
            RequestKind::from_str("settings_change").unwrap(),
            RequestKind::SettingsChange
        );
        for state in [
            RequestState::SettingChanged,
            RequestState::Declined,
            RequestState::Expired,
        ] {
            assert_eq!(RequestState::from_str(state.as_str()).unwrap(), state);
        }
    }
}
