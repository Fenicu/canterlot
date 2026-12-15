//! Источники лимитов: чтение снимка владельца, предпросмотр ручной привязки и
//! сохранение правила «машина + харнесс + группа» без побочных эффектов при чтении.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, PgPool};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    conversations::lock_owner,
    crunch, db,
    limits::Window,
    model::{HoldReason, PauseReason},
    quota_identity::{
        self, BindingAvailability, BindingKey, BindingOverride, BindingTarget,
        BindingValidationError, ConflictReason, LegacyReason, ModelEvidence, ProviderGroup,
        QuotaIdentity, QuotaPair, QuotaSnapshot, ReadingState, ResolutionOrigin, binding_views,
        resolve, validate_key, validate_target,
    },
    quota_snapshot::load_snapshot_in_tx,
    quota_store::{self, QuotaStoreError},
    subscription_registry,
};

const OWNER_NOTICE: &str = "Настройка описывает расход уже подключённого источника и не меняет способ оплаты, входа, модель, соединение, ключи, аккаунты CLI или числовые пороги. Она не разрешает запуск платной модели и не гарантирует остановку идущего запроса или остаток при параллельной работе.";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProviderGroupView {
    Native,
    Prefix { prefix: String },
}

impl ProviderGroupView {
    fn from_group(group: &ProviderGroup) -> Self {
        match group {
            ProviderGroup::Native => Self::Native,
            ProviderGroup::Prefix(prefix) => Self::Prefix {
                prefix: prefix.clone(),
            },
        }
    }

    fn to_group(&self) -> ProviderGroup {
        match self {
            Self::Native => ProviderGroup::Native,
            Self::Prefix { prefix } => ProviderGroup::Prefix(prefix.clone()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LimitSourceKeyView {
    pub machine_id: Uuid,
    pub harness: String,
    pub group: ProviderGroupView,
}

impl LimitSourceKeyView {
    fn to_key(&self) -> Result<BindingKey, LimitSourcesError> {
        BindingKey::new(self.machine_id, &self.harness, self.group.to_group())
            .map_err(|_| LimitSourcesError::InvalidKey)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LimitSourceAction {
    Auto,
    Pair {
        subscription: String,
        account: String,
    },
    Outside,
}

impl LimitSourceAction {
    fn target(&self) -> Result<Option<BindingTarget>, LimitSourcesError> {
        match self {
            Self::Auto => Ok(None),
            Self::Outside => Ok(Some(BindingTarget::Outside)),
            Self::Pair {
                subscription,
                account,
            } => QuotaPair::new(subscription.clone(), account.clone())
                .map(|pair| Some(BindingTarget::Pair(pair)))
                .map_err(|_| {
                    LimitSourcesError::InvalidBinding(BindingValidationError::InvalidTarget)
                }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LimitSourceTargetView {
    Pair {
        subscription: String,
        subscription_label: String,
        short_label: String,
        account: String,
    },
    Outside,
}

fn target_view(target: &BindingTarget) -> LimitSourceTargetView {
    match target {
        BindingTarget::Pair(pair) => {
            let subscription = subscription_registry::by_id(&pair.subscription);
            LimitSourceTargetView::Pair {
                subscription: pair.subscription.clone(),
                subscription_label: subscription
                    .map(|s| s.label.to_owned())
                    .unwrap_or_else(|| pair.subscription.clone()),
                short_label: subscription
                    .map(|s| s.short_label.to_owned())
                    .unwrap_or_else(|| pair.subscription.clone()),
                account: pair.account.clone(),
            }
        }
        BindingTarget::Outside => LimitSourceTargetView::Outside,
    }
}

fn target_wire(target: &BindingTarget) -> serde_json::Value {
    match target {
        BindingTarget::Pair(pair) => serde_json::json!({
            "kind": "pair",
            "subscription": pair.subscription,
            "account": pair.account,
        }),
        BindingTarget::Outside => serde_json::json!({"kind": "outside"}),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitReadingView {
    Observed,
    Missing,
}

impl From<ReadingState> for LimitReadingView {
    fn from(value: ReadingState) -> Self {
        match value {
            ReadingState::Observed => Self::Observed,
            ReadingState::Missing => Self::Missing,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitEvidenceView {
    Confirmed,
    PendingListed,
    PendingUnlisted,
    Legacy,
}

impl From<ModelEvidence> for LimitEvidenceView {
    fn from(value: ModelEvidence) -> Self {
        match value {
            ModelEvidence::Confirmed => Self::Confirmed,
            ModelEvidence::PendingListed => Self::PendingListed,
            ModelEvidence::PendingUnlisted => Self::PendingUnlisted,
            ModelEvidence::Legacy => Self::Legacy,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LimitOriginView {
    Auto,
    Manual { revision: i64 },
}

impl From<ResolutionOrigin> for LimitOriginView {
    fn from(value: ResolutionOrigin) -> Self {
        match value {
            ResolutionOrigin::Auto => Self::Auto,
            ResolutionOrigin::Manual { revision } => Self::Manual { revision },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitConflictCode {
    ForeignOwner,
    UnknownTargetMachine,
    ConflictingLocalLabels,
    LocalSourceLabelMismatch,
    ManualTargetUnavailable,
    InvalidNativeOverride,
    InvalidStoredRule,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitConflictView {
    pub code: LimitConflictCode,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<LimitSourceTargetView>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitLegacyCode {
    UnknownHarness,
    MissingModel,
    LegacyModelId,
    UnconfirmedModel,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitLegacyView {
    pub code: LimitLegacyCode,
    pub text: String,
}

fn pair_display(subscription: &str, account: &str) -> String {
    let label = subscription_registry::by_id(subscription)
        .map(|item| item.label)
        .unwrap_or(subscription);
    format!("{label}@{account}")
}

fn origin_text(origin: ResolutionOrigin) -> String {
    match origin {
        ResolutionOrigin::Auto => "авто".to_owned(),
        ResolutionOrigin::Manual { revision } => format!("вручную, ревизия {revision}"),
    }
}

fn conflict_view(reason: &ConflictReason) -> LimitConflictView {
    match reason {
        ConflictReason::ForeignOwner => LimitConflictView {
            code: LimitConflictCode::ForeignOwner,
            text: "Владелец снимка не совпадает".to_owned(),
            accounts: Vec::new(),
            target: None,
        },
        ConflictReason::UnknownTargetMachine => LimitConflictView {
            code: LimitConflictCode::UnknownTargetMachine,
            text: "Машина не найдена у владельца".to_owned(),
            accounts: Vec::new(),
            target: None,
        },
        ConflictReason::ConflictingLocalLabels { accounts } => LimitConflictView {
            code: LimitConflictCode::ConflictingLocalLabels,
            text: format!(
                "На машине несколько локальных меток одной подписки: {}",
                accounts.join(", ")
            ),
            accounts: accounts.clone(),
            target: None,
        },
        ConflictReason::LocalSourceLabelMismatch { auto, local } => LimitConflictView {
            code: LimitConflictCode::LocalSourceLabelMismatch,
            text: format!(
                "Локальный источник сообщает другую метку ({}); авто правило выбрало бы {auto}; нужна явная привязка",
                local.join(", ")
            ),
            accounts: local.clone(),
            target: None,
        },
        ConflictReason::ManualTargetUnavailable { pair } => LimitConflictView {
            code: LimitConflictCode::ManualTargetUnavailable,
            text: format!(
                "Выбранная пара {} больше не предлагается машинами владельца",
                pair_display(&pair.subscription, &pair.account)
            ),
            accounts: Vec::new(),
            target: Some(target_view(&BindingTarget::Pair(pair.clone()))),
        },
        ConflictReason::InvalidNativeOverride { target, .. } => LimitConflictView {
            code: LimitConflictCode::InvalidNativeOverride,
            text: "Нативный источник нельзя отвязать или перенаправить".to_owned(),
            accounts: Vec::new(),
            target: Some(target_view(target)),
        },
        ConflictReason::InvalidStoredRule => LimitConflictView {
            code: LimitConflictCode::InvalidStoredRule,
            text: "Сохранённое правило имеет недопустимый вид; сбросьте его".to_owned(),
            accounts: Vec::new(),
            target: None,
        },
    }
}

fn legacy_view(reason: LegacyReason) -> LimitLegacyView {
    let (code, text) = match reason {
        LegacyReason::UnknownHarness => (LimitLegacyCode::UnknownHarness, "Харнесс неизвестен"),
        LegacyReason::MissingModel => (LimitLegacyCode::MissingModel, "Модель не выбрана"),
        LegacyReason::LegacyModelId => (
            LimitLegacyCode::LegacyModelId,
            "Идентификатор модели без провайдера не доказывает подписку или освобождение",
        ),
        LegacyReason::UnconfirmedModel => (
            LimitLegacyCode::UnconfirmedModel,
            "Модель не подтверждена каталогом машины",
        ),
    };
    LimitLegacyView {
        code,
        text: text.to_owned(),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LimitResolutionView {
    Subscription {
        subscription: String,
        subscription_label: String,
        account: String,
        origin: LimitOriginView,
        readings: LimitReadingView,
        evidence: LimitEvidenceView,
        summary: String,
    },
    Outside {
        origin: LimitOriginView,
        evidence: LimitEvidenceView,
        summary: String,
    },
    Conflict {
        reason: LimitConflictView,
        evidence: LimitEvidenceView,
        summary: String,
    },
    Legacy {
        reason: LimitLegacyView,
        summary: String,
    },
}

fn resolution_view(identity: &QuotaIdentity) -> LimitResolutionView {
    match identity {
        QuotaIdentity::Subscription {
            pair,
            origin,
            readings,
            evidence,
            ..
        } => {
            let subscription = subscription_registry::by_id(&pair.subscription);
            let label = subscription
                .map(|item| item.label.to_owned())
                .unwrap_or_else(|| pair.subscription.clone());
            let readings_view: LimitReadingView = (*readings).into();
            let mut summary = format!(
                "Расход подписки: {} ({})",
                pair_display(&pair.subscription, &pair.account),
                origin_text(*origin)
            );
            if *readings == ReadingState::Missing {
                summary.push_str("; показаний пока нет");
            }
            LimitResolutionView::Subscription {
                subscription: pair.subscription.clone(),
                subscription_label: label,
                account: pair.account.clone(),
                origin: (*origin).into(),
                readings: readings_view,
                evidence: (*evidence).into(),
                summary,
            }
        }
        QuotaIdentity::Outside {
            origin, evidence, ..
        } => LimitResolutionView::Outside {
            origin: (*origin).into(),
            evidence: (*evidence).into(),
            summary: format!("Вне подписки ({})", origin_text(*origin)),
        },
        QuotaIdentity::Conflict {
            reason, evidence, ..
        } => {
            let view = conflict_view(reason);
            let summary = format!("Конфликт привязки: {}", view.text);
            LimitResolutionView::Conflict {
                reason: view,
                evidence: (*evidence).into(),
                summary,
            }
        }
        QuotaIdentity::LegacyUnknown { reason, .. } => {
            let view = legacy_view(*reason);
            LimitResolutionView::Legacy {
                summary: format!("Неопределённость: {}", view.text),
                reason: view,
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitMachineView {
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitPhysicalView {
    /// Провайдер, от имени которого харнесс сообщает показания.
    pub provider: String,
    /// Проверенная метка учётной записи; негодная читается как `owner`.
    pub account: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitSourceModelView {
    pub model: String,
    pub resolution: LimitResolutionView,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitSourceConsumerView {
    pub machine_id: Uuid,
    pub machine_name: String,
    pub harness: String,
    pub group: ProviderGroupView,
    pub physical: LimitPhysicalView,
    pub models: Vec<LimitSourceModelView>,
    pub options: Vec<LimitSourceTargetView>,
    pub allows_outside: bool,
    pub rule_revision: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitSourcePairView {
    pub subscription: String,
    pub subscription_label: String,
    pub short_label: String,
    pub account: String,
    pub machines: Vec<LimitMachineView>,
    pub readings: LimitReadingView,
    pub summary: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitBindingAvailabilityView {
    Available,
    OrphanedKey,
    OrphanedTarget,
    InvalidNativeTarget,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitSourceRuleView {
    pub machine_id: Uuid,
    pub machine_name: Option<String>,
    pub harness: String,
    pub group: ProviderGroupView,
    pub target: LimitSourceTargetView,
    pub revision: i64,
    pub availability: LimitBindingAvailabilityView,
    pub orphaned: bool,
    pub reset_allowed: bool,
    pub summary: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitLegacyModelView {
    pub machine_id: Uuid,
    pub machine_name: String,
    pub harness: String,
    pub model: String,
    pub resolution: LimitResolutionView,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitSourcesView {
    pub revision: i64,
    pub machines: Vec<LimitMachineView>,
    pub sources: Vec<LimitSourcePairView>,
    pub consumers: Vec<LimitSourceConsumerView>,
    pub legacy: Vec<LimitLegacyModelView>,
    pub rules: Vec<LimitSourceRuleView>,
    pub notice: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LimitSourcesPreviewBody {
    pub revision: i64,
    pub key: LimitSourceKeyView,
    pub action: LimitSourceAction,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LimitSourcesPutBody {
    pub revision: i64,
    pub preview_id: String,
    pub key: LimitSourceKeyView,
    pub action: LimitSourceAction,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct LimitSourceRuleBriefView {
    pub target: LimitSourceTargetView,
    pub revision: Option<i64>,
    pub saved: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitSourcesKeyStateView {
    pub rule: Option<LimitSourceRuleBriefView>,
    pub models: Vec<LimitSourceModelView>,
    pub summary: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum LimitImpactEffect {
    HoldsRemoved,
    HoldAdded,
    Conflict,
    TargetChanged,
    AuthorizationReset,
    Unchanged,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitWaitingStateView {
    pub target: String,
    pub waiting: Vec<String>,
    pub other_waiting: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitWaitingImpactView {
    pub conversation_id: Uuid,
    pub title: String,
    pub queued_inputs: i64,
    pub current: LimitWaitingStateView,
    pub proposed: LimitWaitingStateView,
    pub effect: LimitImpactEffect,
    pub reserve_revoked: bool,
    pub wakes_cancelled: i64,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct LimitSourcesPreviewView {
    pub preview_id: String,
    pub revision: i64,
    pub machine_id: Uuid,
    pub machine_name: Option<String>,
    pub harness: String,
    pub group: ProviderGroupView,
    pub action: LimitSourceAction,
    pub changed: bool,
    pub current: LimitSourcesKeyStateView,
    pub proposed: LimitSourcesKeyStateView,
    pub reason: String,
    pub notice: String,
    pub impacts: Vec<LimitWaitingImpactView>,
}

#[derive(Debug)]
pub enum LimitSourcesError {
    Conflict { current_revision: i64 },
    InvalidBinding(BindingValidationError),
    InvalidKey,
    NoManualRule,
    InvalidAction(&'static str),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for LimitSourcesError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

impl From<QuotaStoreError> for LimitSourcesError {
    fn from(error: QuotaStoreError) -> Self {
        match error {
            QuotaStoreError::StaleRevision { current } => Self::Conflict {
                current_revision: current,
            },
            QuotaStoreError::InvalidBinding(error) => Self::InvalidBinding(error),
            QuotaStoreError::NotFound => {
                Self::InvalidBinding(BindingValidationError::ForeignMachine)
            }
            QuotaStoreError::Db(error) => Self::Db(error),
            _ => Self::InvalidAction("store_rejected_binding"),
        }
    }
}

fn subscription_order(id: &str) -> usize {
    subscription_registry::SUBSCRIPTIONS
        .iter()
        .position(|item| item.id == id)
        .unwrap_or(usize::MAX)
}

fn key_state(
    snapshot: &QuotaSnapshot,
    owner_id: Uuid,
    key: &BindingKey,
) -> LimitSourcesKeyStateView {
    let rule = snapshot
        .overrides
        .get(key)
        .map(|rule| LimitSourceRuleBriefView {
            target: target_view(&rule.target),
            revision: Some(rule.revision),
            saved: true,
        });
    let mut models = Vec::new();
    if let Some(harness) = snapshot.harness(key.machine_id, &key.harness) {
        let mut listed: Vec<String> = harness
            .models
            .iter()
            .filter(|model| {
                quota_identity::binding_group_for_model(&key.harness, model)
                    .ok()
                    .is_some_and(|group| group == key.group)
            })
            .cloned()
            .collect();
        listed.sort();
        for model in listed {
            let identity = resolve(
                snapshot,
                &quota_identity::ResolveQuery {
                    owner_id,
                    machine_id: key.machine_id,
                    harness: &key.harness,
                    model: &model,
                    evidence: ModelEvidence::Confirmed,
                },
            );
            models.push(LimitSourceModelView {
                model,
                resolution: resolution_view(&identity),
            });
        }
    }
    let summary = if models.is_empty() {
        if !quota_identity::key_present(snapshot, key) {
            match rule {
                Some(_) => "Ключ отсутствует в каталоге машины; сохранённое правило видно и может быть сброшено.".to_owned(),
                None => "Ключ отсутствует в каталоге машины.".to_owned(),
            }
        } else {
            "В группе нет моделей в каталоге машины.".to_owned()
        }
    } else {
        let unique: BTreeSet<String> = models
            .iter()
            .map(|item| resolution_summary(&item.resolution).to_owned())
            .collect();
        unique.into_iter().collect::<Vec<_>>().join("; ")
    };
    LimitSourcesKeyStateView {
        rule,
        models,
        summary,
    }
}

fn resolution_summary(resolution: &LimitResolutionView) -> &str {
    match resolution {
        LimitResolutionView::Subscription { summary, .. }
        | LimitResolutionView::Outside { summary, .. }
        | LimitResolutionView::Conflict { summary, .. }
        | LimitResolutionView::Legacy { summary, .. } => summary,
    }
}

fn canonical_origin(origin: ResolutionOrigin) -> serde_json::Value {
    match origin {
        ResolutionOrigin::Auto => serde_json::json!("auto"),
        ResolutionOrigin::Manual { revision } => serde_json::json!({"manual": revision}),
    }
}

fn canonical_target(identity: &QuotaIdentity) -> serde_json::Value {
    match identity {
        QuotaIdentity::Subscription { pair, origin, .. } => serde_json::json!({
            "kind": "subscription",
            "subscription": pair.subscription,
            "account": pair.account,
            "origin": canonical_origin(*origin),
        }),
        QuotaIdentity::Outside { origin, .. } => serde_json::json!({
            "kind": "outside",
            "origin": canonical_origin(*origin),
        }),
        QuotaIdentity::Conflict { reason, .. } => {
            let reason = match reason {
                ConflictReason::ForeignOwner => serde_json::json!("foreign_owner"),
                ConflictReason::UnknownTargetMachine => {
                    serde_json::json!("unknown_target_machine")
                }
                ConflictReason::ConflictingLocalLabels { accounts } => {
                    let mut accounts = accounts.clone();
                    accounts.sort();
                    serde_json::json!({"conflicting_local_labels": accounts})
                }
                ConflictReason::LocalSourceLabelMismatch { auto, local } => {
                    let mut local = local.clone();
                    local.sort();
                    serde_json::json!({
                        "local_source_label_mismatch": {"auto": auto, "local": local}
                    })
                }
                ConflictReason::ManualTargetUnavailable { pair } => serde_json::json!({
                    "manual_target_unavailable": {
                        "subscription": pair.subscription,
                        "account": pair.account,
                    }
                }),
                ConflictReason::InvalidNativeOverride { key, target } => serde_json::json!({
                    "invalid_native_override": {
                        "machine_id": key.machine_id,
                        "harness": key.harness,
                        "group_kind": key.group.kind(),
                        "provider_group": key.group.value(),
                        "target": target_wire(target),
                    }
                }),
                ConflictReason::InvalidStoredRule => serde_json::json!("invalid_stored_rule"),
            };
            serde_json::json!({"kind": "conflict", "reason": reason})
        }
        QuotaIdentity::LegacyUnknown { reason, .. } => {
            let code = match reason {
                LegacyReason::UnknownHarness => "unknown_harness",
                LegacyReason::MissingModel => "missing_model",
                LegacyReason::LegacyModelId => "legacy_model_id",
                LegacyReason::UnconfirmedModel => "unconfirmed_model",
            };
            serde_json::json!({"kind": "legacy", "reason": code})
        }
    }
}

fn wake_material(payload: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "hold_key": payload.get("hold_key").and_then(serde_json::Value::as_str),
        "provider": payload.get("provider").and_then(serde_json::Value::as_str),
        "window": payload.get("window").and_then(serde_json::Value::as_str),
        "account": payload
            .get("account")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(canterlot_proto::limits::OWNER_ACCOUNT),
        "verified": payload.get("verified").and_then(serde_json::Value::as_bool).unwrap_or(false),
        "one_shot": payload.get("one_shot").and_then(serde_json::Value::as_bool).unwrap_or(false),
        "unmetered": payload.get("unmetered").and_then(serde_json::Value::as_bool).unwrap_or(false),
    })
}

fn preview_hash(
    snapshot: &QuotaSnapshot,
    key: &BindingKey,
    action: &LimitSourceAction,
    material: &[serde_json::Value],
) -> String {
    let snapshot_value = serde_json::json!({
        "owner_id": snapshot.owner_id,
        "binding_revision": snapshot.binding_revision,
        "config_generation": snapshot.config_generation,
        "machines": snapshot.machines.values().map(|machine| serde_json::json!({
            "id": machine.id,
            "name": machine.name,
        })).collect::<Vec<_>>(),
        "harnesses": snapshot.harnesses.values().map(|harness| serde_json::json!({
            "machine_id": harness.machine_id,
            "harness": harness.harness,
            "provider": harness.provider,
            "account": harness.account,
            "models": harness.models,
        })).collect::<Vec<_>>(),
        "sources": snapshot.sources.values().map(|source| serde_json::json!({
            "subscription": source.pair.subscription,
            "account": source.pair.account,
            "machines": source.machines.iter().map(Uuid::to_string).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "overrides": snapshot.overrides.values().map(|rule| serde_json::json!({
            "machine_id": rule.key.machine_id,
            "harness": rule.key.harness,
            "group_kind": rule.key.group.kind(),
            "provider_group": rule.key.group.value(),
            "target": target_wire(&rule.target),
            "revision": rule.revision,
        })).collect::<Vec<_>>(),
        "generations": snapshot.generations.iter().map(|(key, generation)| serde_json::json!({
            "machine_id": key.machine_id,
            "harness": key.harness,
            "group_kind": key.group.kind(),
            "provider_group": key.group.value(),
            "generation": generation,
        })).collect::<Vec<_>>(),
        "key": {
            "machine_id": key.machine_id,
            "harness": key.harness,
            "group_kind": key.group.kind(),
            "provider_group": key.group.value(),
        },
        "action": action,
        "material_effects": material,
    });
    let encoded = serde_json::to_vec(&snapshot_value).expect("preview snapshot serialises");
    let mut hasher = Sha256::new();
    hasher.update(b"canterlot:limit-sources-preview:v2:");
    hasher.update(encoded);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join("")
}

async fn owned_machine_check(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let owner: Option<Uuid> = sqlx::query_scalar("select owner_id from machines where id=$1")
        .bind(machine_id)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(owner.is_none_or(|owner| owner == owner_id))
}

fn subscription_windows(subscription: &str) -> Vec<Window> {
    subscription_registry::by_id(subscription)
        .map(|item| item.windows.to_vec())
        .unwrap_or_default()
}

fn window_label(window: &str) -> &str {
    match window {
        "five_hour" => "окно 5 часов",
        "weekly" => "неделя",
        "monthly" => "месяц",
        "weekly_fable" => "неделя Fable",
        other => other,
    }
}

fn quota_wait_lines(holds: &[HoldReason], pauses: &[PauseReason]) -> (Vec<String>, bool) {
    let mut lines = Vec::new();
    let mut other = false;
    for hold in holds {
        match hold {
            HoldReason::WeeklyReserve {
                provider, account, ..
            } => lines.push(format!(
                "Удержание недельного резерва: {}",
                pair_display(provider, account)
            )),
            HoldReason::QuotaExhausted {
                provider,
                account,
                window,
                ..
            } => lines.push(format!(
                "Удержание лимита {} ({})",
                pair_display(provider, account),
                window_label(window)
            )),
            _ => other = true,
        }
    }
    for pause in pauses {
        match pause {
            PauseReason::LimitReached {
                provider, account, ..
            } => {
                let label = provider
                    .as_deref()
                    .map(|provider| pair_display(provider, account))
                    .unwrap_or_else(|| format!("метка {account}"));
                lines.push(format!("Пауза лимита {label}"));
            }
            _ => other = true,
        }
    }
    lines.sort();
    lines.dedup();
    (lines, other)
}

#[derive(sqlx::FromRow)]
struct ConversationWaitRow {
    id: Uuid,
    title: String,
    machine_id: Uuid,
    harness: String,
    model: String,
    pending_settings: Option<serde_json::Value>,
    hold_reasons: sqlx::types::Json<Vec<HoldReason>>,
    pause_reasons: sqlx::types::Json<Vec<PauseReason>>,
    reserve_override_until: Option<chrono::DateTime<Utc>>,
    resume_pending: bool,
    resume_intent_generation: i64,
}

fn resolve_row_delivery(
    snapshot: &QuotaSnapshot,
    owner_id: Uuid,
    row: &ConversationWaitRow,
) -> crate::limits_exemption::ResolvedDelivery {
    let pending = row
        .pending_settings
        .as_ref()
        .and_then(|value| value.get("model"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|model| !model.is_empty());
    let model = crate::limits_exemption::next_model(&row.model, row.pending_settings.as_ref());
    crate::limits_exemption::resolve_command_from_snapshot(
        snapshot,
        owner_id,
        row.machine_id,
        &row.harness,
        model,
        pending,
    )
}

/// Уже выданная, но ещё ни разу не захваченная попытка: слот `dispatching`
/// указывает на ожидающий ввод, команда ещё не захвачена и не менялась.
#[derive(sqlx::FromRow)]
struct UnclaimedAttemptRow {
    conversation_id: Uuid,
    input_id: Uuid,
    command_id: Uuid,
    dispatch_attempt: i32,
    execution_id: Option<Uuid>,
    execution_generation: Option<i64>,
    settings_model: Option<String>,
    input_state: String,
    delivery_state: String,
}

fn resolve_attempt_delivery(
    snapshot: &QuotaSnapshot,
    owner_id: Uuid,
    row: &ConversationWaitRow,
    attempt: &UnclaimedAttemptRow,
) -> (crate::limits_exemption::ResolvedDelivery, String, bool) {
    let pending = attempt.settings_model.is_some();
    let sent_model = attempt.settings_model.as_deref().unwrap_or(&row.model);
    let delivery = crate::limits_exemption::resolve_command_from_snapshot(
        snapshot,
        owner_id,
        row.machine_id,
        &row.harness,
        sent_model,
        pending,
    );
    (delivery, sent_model.to_owned(), pending)
}

fn attempt_wait_line(count: i64) -> String {
    format!("Ждут передачи воркеру: {count}")
}

fn attempt_claim_eligible(
    attempt: &crate::limits_exemption::ResolvedDelivery,
    current: &crate::limits_exemption::ResolvedDelivery,
) -> bool {
    crunch::delivery_signature(attempt) == crunch::delivery_signature(current)
        && !(matches!(attempt.evidence(), ModelEvidence::PendingUnlisted)
            && matches!(attempt.identity, QuotaIdentity::LegacyUnknown { .. }))
}

struct PendingWake {
    payload: serde_json::Value,
    epoch_not_stale: bool,
}

type ProviderReserveRow = (
    String,
    String,
    bool,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
);

#[derive(sqlx::FromRow)]
struct ActiveGrantRow {
    conversation_id: Uuid,
    subscription: String,
    account: String,
    episode_id: Uuid,
    binding_machine_id: Uuid,
    binding_harness: String,
    binding_group_kind: String,
    binding_provider_group: String,
}

fn simulate_binding_holds(
    delivery: &crate::limits_exemption::ResolvedDelivery,
    holds: &[HoldReason],
    pauses: &[PauseReason],
    wakes: &[PendingWake],
    reserve_active: &BTreeMap<QuotaPair, (bool, Option<DateTime<Utc>>)>,
) -> (Vec<HoldReason>, Vec<PauseReason>) {
    let harness = delivery.harness.as_str();
    let mut next_holds = holds.to_vec();
    let mut next_pauses = pauses.to_vec();
    match &delivery.identity {
        QuotaIdentity::Conflict { .. } => {}
        QuotaIdentity::Outside { .. } => {
            next_holds.retain(|hold| match hold {
                HoldReason::QuotaExhausted { unmetered, .. } => *unmetered,
                HoldReason::WeeklyReserve { .. } => false,
                _ => true,
            });
            next_pauses.retain(|pause| match pause {
                PauseReason::LimitReached { unmetered, .. } => *unmetered,
                _ => true,
            });
        }
        QuotaIdentity::LegacyUnknown { .. } => {
            next_holds.retain(|hold| match hold {
                HoldReason::QuotaExhausted { unmetered, .. } => !*unmetered,
                HoldReason::WeeklyReserve { .. } => true,
                _ => true,
            });
            next_pauses.retain(|pause| match pause {
                PauseReason::LimitReached { unmetered, .. } => !*unmetered,
                _ => true,
            });
        }
        QuotaIdentity::Subscription { pair, .. } => {
            next_holds.retain(|hold| match hold {
                HoldReason::QuotaExhausted {
                    provider,
                    account,
                    window,
                    unmetered: false,
                    ..
                } => {
                    crunch::quota_hold_matches_pair(provider, account, pair, harness)
                        && crunch::window_text_applies_to_model(window, &delivery.model)
                }
                HoldReason::QuotaExhausted {
                    unmetered: true, ..
                } => false,
                HoldReason::WeeklyReserve {
                    provider, account, ..
                } => crunch::weekly_hold_matches_pair(provider, account, pair),
                _ => true,
            });
            next_pauses.retain(|pause| match pause {
                PauseReason::LimitReached { window, .. } => {
                    matches!(crunch::pause_matches_pair(pause, pair, harness), Some(true))
                        && window.as_deref().is_none_or(|window| {
                            crunch::window_text_applies_to_model(window, &delivery.model)
                        })
                }
                _ => true,
            });
        }
    }
    // Отмена старых заданий пробуждения силой смены привязки снимает удержание,
    // которое это задание будило, если эпоха задания ещё не устарела.
    for wake in wakes {
        if wake.epoch_not_stale {
            crunch::remove_hold_for_wake_payload(&mut next_holds, &wake.payload);
        }
    }
    if !delivery.conflict()
        && let Some(pair) = crunch::delivery_effective_pair(delivery)
        && subscription_windows(&pair.subscription).contains(&Window::Weekly)
    {
        let (active, resets_at) = reserve_active.get(&pair).copied().unwrap_or((false, None));
        if active {
            let desired = HoldReason::WeeklyReserve {
                provider: pair.subscription.clone(),
                account: pair.account.clone(),
                resets_at,
            };
            if let Some(index) = next_holds.iter().position(|hold| {
                matches!(
                    hold,
                    HoldReason::WeeklyReserve { provider, account, .. }
                        if crunch::weekly_hold_matches_pair(provider, account, &pair)
                )
            }) {
                if next_holds[index] != desired {
                    next_holds[index] = desired;
                }
            } else {
                next_holds.push(desired);
            }
        } else {
            next_holds.retain(|hold| {
                !matches!(
                    hold,
                    HoldReason::WeeklyReserve { provider, account, .. }
                        if crunch::weekly_hold_matches_pair(provider, account, &pair)
                )
            });
        }
    }
    (next_holds, next_pauses)
}

async fn build_impacts(
    conn: &mut PgConnection,
    owner_id: Uuid,
    snapshot: &QuotaSnapshot,
    proposed_snapshot: &QuotaSnapshot,
    key: &BindingKey,
    apply_changes: bool,
) -> Result<(Vec<LimitWaitingImpactView>, Vec<serde_json::Value>), sqlx::Error> {
    let rows: Vec<ConversationWaitRow> = sqlx::query_as(
        "select c.id,c.title,c.machine_id,c.harness,c.model,c.pending_settings,
                q.hold_reasons,q.pause_reasons,c.reserve_override_until,
                c.resume_pending,c.resume_intent_generation
           from conversations c join queue_state q on q.conversation_id=c.id
          where c.owner_id=$1 and c.machine_id=$2 and c.harness=$3
          order by c.id",
    )
    .bind(owner_id)
    .bind(key.machine_id)
    .bind(&key.harness)
    .fetch_all(&mut *conn)
    .await?;
    let ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
    let queued_rows: Vec<(Uuid, Uuid)> = if ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as(
            "select conversation_id, id from inputs
              where conversation_id=any($1) and state='queued'
              order by conversation_id, id",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?
    };
    let mut queued_by_conversation: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    for (conversation_id, input_id) in queued_rows {
        queued_by_conversation
            .entry(conversation_id)
            .or_default()
            .push(input_id);
    }
    let attempt_rows: Vec<UnclaimedAttemptRow> = if ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as(
            "select q.conversation_id, i.id as input_id, i.command_id,
                    c.dispatch_attempt, c.execution_id, c.execution_generation,
                    nullif(c.payload->'settings'->>'model','') as settings_model,
                    i.state as input_state, c.delivery_state
               from queue_state q
               join inputs i on i.id=q.run_slot_input_id and i.conversation_id=q.conversation_id
               join commands c on c.id=i.command_id
              where q.conversation_id=any($1)
                and q.run_slot='dispatching'
                and q.run_slot_attempt=c.dispatch_attempt
                and c.kind='deliver_input'
                and c.delivery_state='pending'
                and c.dispatch_claimed_at is null
                and i.state='dispatched'
              order by q.conversation_id, i.id",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?
    };
    let mut attempts_by_conversation: BTreeMap<Uuid, Vec<UnclaimedAttemptRow>> = BTreeMap::new();
    for attempt in attempt_rows {
        attempts_by_conversation
            .entry(attempt.conversation_id)
            .or_default()
            .push(attempt);
    }
    let wake_rows: Vec<(Uuid, Uuid, serde_json::Value)> = if ids.is_empty() {
        Vec::new()
    } else {
        sqlx::query_as(
            "select id, conversation_id, payload from scheduled_jobs
              where conversation_id=any($1) and kind='wake' and state='pending'
              order by conversation_id, id",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?
    };
    let wake_job_ids: Vec<Uuid> = wake_rows.iter().map(|(job_id, _, _)| *job_id).collect();
    let wake_epochs: BTreeMap<Uuid, crate::quota_store::WakeEpoch> = if wake_job_ids.is_empty() {
        BTreeMap::new()
    } else {
        let rows: Vec<(Uuid, Uuid, Uuid, String, i64, i64, i64)> = sqlx::query_as(
            "select job_id, owner_id, conversation_id, reason_key,
                    conversation_generation, hold_generation, intent_generation
               from quota_wake_epochs where owner_id=$1 and job_id=any($2)",
        )
        .bind(owner_id)
        .bind(&wake_job_ids)
        .fetch_all(&mut *conn)
        .await?;
        rows.into_iter()
            .map(
                |(
                    job_id,
                    owner_id,
                    conversation_id,
                    reason_key,
                    conversation_generation,
                    hold_generation,
                    intent_generation,
                )| {
                    (
                        job_id,
                        crate::quota_store::WakeEpoch {
                            job_id,
                            owner_id,
                            conversation_id,
                            reason_key,
                            conversation_generation,
                            hold_generation,
                            intent_generation,
                        },
                    )
                },
            )
            .collect()
    };
    let mut wakes_by_conversation: BTreeMap<Uuid, Vec<(Uuid, serde_json::Value)>> = BTreeMap::new();
    for (job_id, conversation_id, payload) in wake_rows {
        wakes_by_conversation
            .entry(conversation_id)
            .or_default()
            .push((job_id, payload));
    }
    let conversation_states: BTreeMap<Uuid, (i64, String)> = if ids.is_empty() {
        BTreeMap::new()
    } else {
        sqlx::query_as(
            "select conversation_id, hold_generation, effective_key
               from quota_conversation_state
              where owner_id=$1 and conversation_id=any($2)
              order by conversation_id",
        )
        .bind(owner_id)
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|(id, generation, key): (Uuid, i64, String)| (id, (generation, key)))
        .collect()
    };
    let hold_epochs: BTreeMap<(Uuid, String), i64> = if ids.is_empty() {
        BTreeMap::new()
    } else {
        sqlx::query_as(
            "select conversation_id, reason_key, generation
               from quota_hold_epochs
              where owner_id=$1 and conversation_id=any($2)",
        )
        .bind(owner_id)
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .map(|(id, key, generation): (Uuid, String, i64)| ((id, key), generation))
        .collect()
    };
    let grants: Vec<ActiveGrantRow> = sqlx::query_as(
        "select conversation_id, subscription, account, episode_id,
                binding_machine_id, binding_harness,
                binding_group_kind, binding_provider_group
           from quota_reserve_grants
          where owner_id=$1 and revoked_at is null
          order by conversation_id, subscription, account, episode_id",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut grant_map: BTreeMap<Uuid, Vec<serde_json::Value>> = BTreeMap::new();
    let mut relevant_grant_conversations: BTreeSet<Uuid> = BTreeSet::new();
    for grant in grants {
        if grant.binding_machine_id == key.machine_id
            && grant.binding_harness == key.harness
            && ProviderGroup::parse(&grant.binding_group_kind, &grant.binding_provider_group)
                .as_ref()
                == Some(&key.group)
        {
            relevant_grant_conversations.insert(grant.conversation_id);
        }
        grant_map
            .entry(grant.conversation_id)
            .or_default()
            .push(serde_json::json!({
                "subscription": grant.subscription,
                "account": grant.account,
                "episode_id": grant.episode_id,
            }));
    }
    let reserve_rows: Vec<ProviderReserveRow> = sqlx::query_as(
        "select provider, account, weekly_reserve_active,
                weekly_reserve_resets_at, weekly_resets_at
           from provider_limits order by provider, account",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut reserve_active = BTreeMap::new();
    for (provider, account, active, stored, current) in reserve_rows {
        let Ok(pair) = QuotaPair::new(provider, account) else {
            continue;
        };
        let value = if active {
            let new_window = matches!(
                (current, stored),
                (Some(current), Some(stored))
                    if current > stored + chrono::TimeDelta::hours(1)
            );
            let resets_at = if new_window {
                current.or(stored)
            } else {
                stored.or(current)
            };
            (true, resets_at)
        } else {
            (false, None)
        };
        reserve_active.insert(pair, value);
    }
    let mut impacts = Vec::new();
    let mut material = Vec::new();
    for row in rows {
        let current_delivery = resolve_row_delivery(snapshot, owner_id, &row);
        let proposed_delivery = resolve_row_delivery(proposed_snapshot, owner_id, &row);
        let group = crunch::delivery_binding_group(&current_delivery);
        if group.as_ref() != Some(&key.group) {
            continue;
        }
        let current_resolution = resolution_view(&current_delivery.identity);
        let proposed_resolution = resolution_view(&proposed_delivery.identity);
        let current_canonical = canonical_target(&current_delivery.identity);
        let proposed_canonical = canonical_target(&proposed_delivery.identity);
        let raw_attempts = attempts_by_conversation.remove(&row.id).unwrap_or_default();
        let mut attempt_materials = Vec::new();
        let mut relevant_attempts = 0_i64;
        let mut requeue_attempts = 0_i64;
        let mut attempt_target_changed = false;
        let mut attempt_conflict_now = false;
        let mut attempt_conflict_next = false;
        for attempt in raw_attempts {
            let (attempt_current, sent_model, pending) =
                resolve_attempt_delivery(snapshot, owner_id, &row, &attempt);
            let (attempt_proposed, _, _) =
                resolve_attempt_delivery(proposed_snapshot, owner_id, &row, &attempt);
            let claim_eligible = attempt_claim_eligible(&attempt_current, &current_delivery);
            relevant_attempts += 1;
            let (target_current, target_proposed) = if claim_eligible {
                (
                    canonical_target(&attempt_current.identity),
                    canonical_target(&attempt_proposed.identity),
                )
            } else {
                requeue_attempts += 1;
                (current_canonical.clone(), proposed_canonical.clone())
            };
            if target_current != target_proposed {
                attempt_target_changed = true;
            }
            if claim_eligible {
                attempt_conflict_now |=
                    matches!(attempt_current.identity, QuotaIdentity::Conflict { .. });
                attempt_conflict_next |=
                    matches!(attempt_proposed.identity, QuotaIdentity::Conflict { .. });
            }
            let frozen_target = canonical_target(&attempt_current.identity);
            attempt_materials.push(serde_json::json!({
                "input_id": attempt.input_id,
                "command_id": attempt.command_id,
                "dispatch_attempt": attempt.dispatch_attempt,
                "execution_id": attempt.execution_id,
                "execution_generation": attempt.execution_generation,
                "input_state": attempt.input_state,
                "delivery_state": attempt.delivery_state,
                "slot": {
                    "kind": "dispatching",
                    "input_id": attempt.input_id,
                    "attempt": attempt.dispatch_attempt,
                },
                "claim_state": if claim_eligible { "unclaimed" } else { "requeue" },
                "claim_eligible": claim_eligible,
                "requeue": !claim_eligible,
                "model": sent_model.clone(),
                "frozen_model": sent_model,
                "effective_model": current_delivery.model.clone(),
                "pending": pending,
                "effective_pending": current_delivery.pending,
                "frozen_target": frozen_target,
                "current": target_current,
                "proposed": target_proposed,
            }));
        }
        let queued_ids = queued_by_conversation
            .get(&row.id)
            .cloned()
            .unwrap_or_default();
        let queued_only = queued_ids.len() as i64;
        let queued_inputs = queued_only + relevant_attempts;
        let raw_wakes = wakes_by_conversation
            .get(&row.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let state = conversation_states
            .get(&row.id)
            .map(|(generation, key)| (key.as_str(), *generation));
        let proposed_signature = crunch::delivery_signature(&proposed_delivery);
        let (proposed_generation, conversation_changed) = if apply_changes {
            crate::quota_store::next_binding_change_generation(&proposed_signature, state)
        } else {
            (state.map(|(_, generation)| generation).unwrap_or(0), false)
        };
        let proposed_pair = crunch::delivery_effective_pair(&proposed_delivery);
        let wakes: Vec<PendingWake> = raw_wakes
            .iter()
            .map(|(job_id, payload)| {
                let reason_key = crunch::wake_reason_key_from_payload(payload);
                let hold_generation = hold_epochs
                    .get(&(row.id, reason_key.clone()))
                    .copied()
                    .unwrap_or(0);
                let active_hold = row
                    .hold_reasons
                    .0
                    .iter()
                    .any(|hold| crate::quota_store::hold_matches_reason_key(hold, &reason_key));
                let legacy_preserved = proposed_pair.as_ref().is_some_and(|pair| {
                    pair.subscription == "kimi"
                        && crunch::legacy_pi_kimi_wake_proven(
                            &proposed_delivery,
                            &row.hold_reasons.0,
                            payload,
                        )
                });
                let verdict = crate::quota_store::wake_epoch_verdict_with_legacy(
                    wake_epochs.get(job_id),
                    owner_id,
                    row.id,
                    *job_id,
                    &reason_key,
                    proposed_generation,
                    hold_generation,
                    row.resume_intent_generation,
                    active_hold,
                    legacy_preserved,
                );
                PendingWake {
                    payload: payload.clone(),
                    epoch_not_stale: verdict != crate::quota_store::WakeEpochCheck::Stale,
                }
            })
            .collect();
        let old_wake_count = wakes.len() as i64;
        let has_grant = grant_map.contains_key(&row.id);
        let has_relevant_grant = relevant_grant_conversations.contains(&row.id);
        let override_present = row.reserve_override_until.is_some();
        let current_has_waiting = !row.hold_reasons.0.is_empty()
            || !row.pause_reasons.0.is_empty()
            || queued_inputs > 0
            || old_wake_count > 0
            || has_grant
            || override_present;
        let (mut current_waiting, current_other) =
            quota_wait_lines(&row.hold_reasons.0, &row.pause_reasons.0);
        let mut queue_changed = false;
        let (proposed_holds, proposed_pauses, reattached, wakes_cancelled) = if apply_changes {
            let (proposed_holds, proposed_pauses) = simulate_binding_holds(
                &proposed_delivery,
                &row.hold_reasons.0,
                &row.pause_reasons.0,
                &wakes,
                &reserve_active,
            );
            let reattached = if proposed_delivery.conflict() {
                0
            } else {
                proposed_holds
                    .iter()
                    .filter(|hold| matches!(hold, HoldReason::QuotaExhausted { .. }))
                    .count() as i64
            };
            let wakes_cancelled = old_wake_count.saturating_sub(reattached).max(0);
            let content_changed =
                proposed_holds != row.hold_reasons.0 || proposed_pauses != row.pause_reasons.0;
            queue_changed = conversation_changed
                || old_wake_count > 0
                || content_changed
                || has_grant
                || override_present;
            (proposed_holds, proposed_pauses, reattached, wakes_cancelled)
        } else {
            (
                row.hold_reasons.0.clone(),
                row.pause_reasons.0.clone(),
                old_wake_count,
                0,
            )
        };
        let resume_reset = apply_changes && row.resume_pending && queue_changed;
        let proposed_has_waiting = !proposed_holds.is_empty()
            || !proposed_pauses.is_empty()
            || queued_inputs > 0
            || reattached > 0
            || resume_reset
            || (!apply_changes && (has_grant || override_present));
        if !current_has_waiting && !proposed_has_waiting {
            continue;
        }
        let (mut proposed_waiting, proposed_other) =
            quota_wait_lines(&proposed_holds, &proposed_pauses);
        if relevant_attempts > 0 {
            let line = attempt_wait_line(relevant_attempts);
            current_waiting.push(line.clone());
            current_waiting.sort();
            current_waiting.dedup();
            proposed_waiting.push(line);
            proposed_waiting.sort();
            proposed_waiting.dedup();
        }
        let reserve_revoked = apply_changes && (has_relevant_grant || override_present);
        let current_target = resolution_summary(&current_resolution).to_owned();
        let proposed_target = resolution_summary(&proposed_resolution).to_owned();
        let target_changed = current_canonical != proposed_canonical || attempt_target_changed;
        let removed: Vec<String> = current_waiting
            .iter()
            .filter(|line| !proposed_waiting.contains(line))
            .cloned()
            .collect();
        let added: Vec<String> = proposed_waiting
            .iter()
            .filter(|line| !current_waiting.contains(line))
            .cloned()
            .collect();
        let conflict_now = matches!(current_delivery.identity, QuotaIdentity::Conflict { .. })
            || attempt_conflict_now;
        let conflict_next = matches!(proposed_delivery.identity, QuotaIdentity::Conflict { .. })
            || attempt_conflict_next;
        let effect = if conflict_next && !conflict_now {
            LimitImpactEffect::Conflict
        } else if !removed.is_empty() {
            LimitImpactEffect::HoldsRemoved
        } else if !added.is_empty() {
            LimitImpactEffect::HoldAdded
        } else if target_changed {
            LimitImpactEffect::TargetChanged
        } else if reserve_revoked || wakes_cancelled > 0 || resume_reset || conversation_changed {
            LimitImpactEffect::AuthorizationReset
        } else {
            LimitImpactEffect::Unchanged
        };
        let mut reason_parts = Vec::new();
        if !apply_changes {
            reason_parts.push(format!("Цель не изменится: {proposed_target}."));
            reason_parts.push(
                "Сохранённая ручная привязка уже совпадает с выбранной: ревизия, разрешения и таймеры не изменятся."
                    .to_owned(),
            );
        } else if !target_changed {
            reason_parts.push(format!("Цель не изменится: {proposed_target}."));
        } else {
            reason_parts.push(format!(
                "Цель изменится: {current_target} → {proposed_target}."
            ));
        }
        if !removed.is_empty() {
            reason_parts.push(format!("Снимутся ожидания: {}.", removed.join("; ")));
        }
        if !added.is_empty() {
            reason_parts.push(format!("Появятся ожидания: {}.", added.join("; ")));
        }
        if reserve_revoked {
            reason_parts.push(
                "Разрешение тратить резерв будет отозвано; подтверждение резерва потребуется заново."
                    .to_owned(),
            );
        }
        if resume_reset {
            reason_parts.push("Ожидающее автопродолжение будет снято.".to_owned());
        }
        if apply_changes && old_wake_count > 0 && reattached > 0 {
            reason_parts.push(format!(
                "Старые задания пробуждения будут отменены: {old_wake_count}; для сохранившихся удержаний таймеры будут пересозданы: {reattached}."
            ));
        } else if apply_changes && reattached > 0 {
            reason_parts.push(format!(
                "Для сохранившихся удержаний будут созданы задания пробуждения: {reattached}."
            ));
        } else if wakes_cancelled > 0 {
            reason_parts.push(format!(
                "Запланированные пробуждения будут отменены: {wakes_cancelled}."
            ));
        }
        if wakes_cancelled > 0 && reattached > 0 {
            reason_parts.push(format!(
                "Без замены отменятся пробуждения: {wakes_cancelled}."
            ));
        }
        if conflict_next && let LimitResolutionView::Conflict { reason, .. } = &proposed_resolution
        {
            reason_parts.push(format!(
                "Автоматический запуск остановится из-за конфликта: {}.",
                reason.text
            ));
        }
        if proposed_other {
            reason_parts.push("Другие паузы и удержания очереди сохранятся.".to_owned());
        }
        if queued_only > 0 {
            reason_parts.push(format!("В очереди ждёт сообщений: {queued_only}."));
        }
        if relevant_attempts > 0 {
            reason_parts.push(format!("{}.", attempt_wait_line(relevant_attempts)));
        }
        if requeue_attempts > 0 {
            reason_parts.push(format!(
                "Будут возвращены в очередь и выданы заново из-за смены модели: {requeue_attempts}."
            ));
        }
        if apply_changes {
            let mut wake_jobs: Vec<serde_json::Value> = wakes
                .iter()
                .map(|wake| wake_material(&wake.payload))
                .collect();
            wake_jobs.sort_by_key(|value| value.to_string());
            let mut entry = serde_json::json!({
                "conversation_id": row.id,
                "effect": serde_json::to_value(effect).unwrap_or(serde_json::Value::Null),
                "current": {
                    "target": current_canonical.clone(),
                    "waiting": current_waiting.clone(),
                    "other_waiting": current_other,
                },
                "proposed": {
                    "target": proposed_canonical.clone(),
                    "waiting": proposed_waiting.clone(),
                    "other_waiting": proposed_other,
                },
                "reserve_revoked": reserve_revoked,
                "override_present": override_present,
                "resume_pending": row.resume_pending,
                "resume_reset": resume_reset,
                "grants": grant_map.get(&row.id).cloned().unwrap_or_default(),
                "queued_input_ids": queued_ids.iter().map(Uuid::to_string).collect::<Vec<_>>(),
                "wakes": {
                    "old": old_wake_count,
                    "reattached": reattached,
                    "cancelled": wakes_cancelled,
                    "jobs": wake_jobs,
                },
            });
            if !attempt_materials.is_empty() {
                entry["unclaimed_attempts"] = serde_json::Value::Array(attempt_materials);
            }
            material.push(entry);
        }
        impacts.push(LimitWaitingImpactView {
            conversation_id: row.id,
            title: row.title,
            queued_inputs,
            current: LimitWaitingStateView {
                target: current_target,
                waiting: current_waiting,
                other_waiting: current_other,
            },
            proposed: LimitWaitingStateView {
                target: proposed_target,
                waiting: proposed_waiting,
                other_waiting: proposed_other,
            },
            effect,
            reserve_revoked,
            wakes_cancelled,
            reason: reason_parts.join(" "),
        });
    }
    Ok((impacts, material))
}

struct PreparedBinding {
    key: BindingKey,
    target: Option<BindingTarget>,
    proposed_snapshot: QuotaSnapshot,
    no_op: bool,
}

fn bump_proposed_generation(snapshot: &mut QuotaSnapshot, key: &BindingKey) {
    let next = snapshot
        .generations
        .get(key)
        .copied()
        .unwrap_or(0)
        .saturating_add(1);
    snapshot.generations.insert(key.clone(), next);
}

async fn prepare_binding(
    conn: &mut PgConnection,
    owner_id: Uuid,
    snapshot: &QuotaSnapshot,
    key_view: &LimitSourceKeyView,
    action: &LimitSourceAction,
    validate: bool,
) -> Result<PreparedBinding, LimitSourcesError> {
    let key = key_view.to_key()?;
    let target = action.target()?;
    if validate {
        match action {
            LimitSourceAction::Auto => {
                if !owned_machine_check(conn, owner_id, key.machine_id).await? {
                    return Err(LimitSourcesError::InvalidBinding(
                        BindingValidationError::ForeignMachine,
                    ));
                }
                if !snapshot.overrides.contains_key(&key) {
                    return Err(LimitSourcesError::NoManualRule);
                }
            }
            LimitSourceAction::Pair { .. } | LimitSourceAction::Outside => {
                validate_key(snapshot, &key).map_err(LimitSourcesError::InvalidBinding)?;
                if let Some(target) = &target {
                    validate_target(snapshot, &key, target)
                        .map_err(LimitSourcesError::InvalidBinding)?;
                }
            }
        }
    }
    let no_op = matches!(
        action,
        LimitSourceAction::Pair { .. } | LimitSourceAction::Outside
    ) && snapshot
        .overrides
        .get(&key)
        .is_some_and(|rule| target.as_ref().is_some_and(|target| &rule.target == target));
    let mut proposed_snapshot = snapshot.clone();
    match action {
        LimitSourceAction::Auto => {
            proposed_snapshot.overrides.remove(&key);
            bump_proposed_generation(&mut proposed_snapshot, &key);
        }
        _ => {
            if !no_op && let Some(target) = target.clone() {
                proposed_snapshot.overrides.insert(
                    key.clone(),
                    BindingOverride {
                        key: key.clone(),
                        target,
                        revision: snapshot.binding_revision.saturating_add(1),
                    },
                );
                bump_proposed_generation(&mut proposed_snapshot, &key);
            }
        }
    }
    Ok(PreparedBinding {
        key,
        target,
        proposed_snapshot,
        no_op,
    })
}

async fn preview_with_snapshot(
    conn: &mut PgConnection,
    owner_id: Uuid,
    snapshot: &QuotaSnapshot,
    revision: i64,
    key_view: &LimitSourceKeyView,
    action: &LimitSourceAction,
) -> Result<LimitSourcesPreviewView, LimitSourcesError> {
    preview_with_snapshot_mode(conn, owner_id, snapshot, revision, key_view, action, true).await
}

async fn preview_with_snapshot_mode(
    conn: &mut PgConnection,
    owner_id: Uuid,
    snapshot: &QuotaSnapshot,
    revision: i64,
    key_view: &LimitSourceKeyView,
    action: &LimitSourceAction,
    validate: bool,
) -> Result<LimitSourcesPreviewView, LimitSourcesError> {
    if revision != snapshot.binding_revision {
        return Err(LimitSourcesError::Conflict {
            current_revision: snapshot.binding_revision,
        });
    }
    let prepared = prepare_binding(conn, owner_id, snapshot, key_view, action, validate).await?;
    let key = &prepared.key;
    let current = key_state(snapshot, owner_id, key);
    let mut proposed = key_state(&prepared.proposed_snapshot, owner_id, key);
    if !prepared.no_op && !matches!(action, LimitSourceAction::Auto) {
        proposed.rule = proposed.rule.map(|mut rule| {
            rule.saved = false;
            rule.revision = None;
            rule
        });
    }
    let machine_name = snapshot
        .machines
        .get(&key.machine_id)
        .map(|machine| machine.name.clone());
    let (impacts, material) = build_impacts(
        conn,
        owner_id,
        snapshot,
        &prepared.proposed_snapshot,
        key,
        !prepared.no_op,
    )
    .await?;
    let changed = !prepared.no_op
        && (current.rule != proposed.rule
            || current.summary != proposed.summary
            || current.models.len() != proposed.models.len()
            || current.models.iter().zip(&proposed.models).any(|(a, b)| {
                a.model != b.model
                    || resolution_summary(&a.resolution) != resolution_summary(&b.resolution)
            })
            || !material.is_empty());
    let orphan = !quota_identity::key_present(snapshot, key);
    let base_reason = match action {
        LimitSourceAction::Auto => {
            if orphan {
                "Сброс к авто: осиротевшее правило будет удалено, ключ отсутствует в каталоге машины.".to_owned()
            } else {
                "Сброс к авто: ключ снова будет определяться по правилам харнесса и модели.".to_owned()
            }
        }
        LimitSourceAction::Outside => {
            "Явное «Вне подписки»: расход этой группы не будет сопоставляться с квотой подписки. Это меняет только учёт лимитов, а не способ оплаты, входа, модель, соединение, ключи, аккаунты CLI или доступ к платной модели.".to_owned()
        }
        LimitSourceAction::Pair {
            subscription,
            account,
        } => format!(
            "Ручная привязка к {}: показания лимитов этой группы будут учитываться как расход подписки {}. Фактический аккаунт списания, способ оплаты, входа, модель, соединение, ключи и доступ к модели не меняются.",
            pair_display(subscription, account),
            pair_display(subscription, account)
        ),
    };
    let reason = if prepared.no_op {
        format!(
            "Сохранённая ручная привязка уже совпадает с выбранной: ревизия, разрешения и таймеры не изменятся. {base_reason}"
        )
    } else {
        base_reason
    };
    Ok(LimitSourcesPreviewView {
        preview_id: preview_hash(snapshot, key, action, &material),
        revision: snapshot.binding_revision,
        machine_id: key.machine_id,
        machine_name,
        harness: key.harness.clone(),
        group: ProviderGroupView::from_group(&key.group),
        action: action.clone(),
        changed,
        current,
        proposed,
        reason,
        notice: OWNER_NOTICE.to_owned(),
        impacts,
    })
}

pub async fn preview_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    body: &LimitSourcesPreviewBody,
) -> Result<LimitSourcesPreviewView, LimitSourcesError> {
    let snapshot = load_snapshot_in_tx(&mut *conn, owner_id).await?;
    preview_with_snapshot(
        conn,
        owner_id,
        &snapshot,
        body.revision,
        &body.key,
        &body.action,
    )
    .await
}

async fn view_with_snapshot(
    conn: &mut PgConnection,
    owner_id: Uuid,
    snapshot: &QuotaSnapshot,
) -> Result<LimitSourcesView, sqlx::Error> {
    let mut machines: Vec<LimitMachineView> = snapshot
        .machines
        .values()
        .map(|machine| LimitMachineView {
            id: machine.id,
            name: machine.name.clone(),
        })
        .collect();
    machines.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));

    let mut sources: Vec<LimitSourcePairView> = snapshot
        .sources
        .values()
        .map(|source| {
            let subscription = subscription_registry::by_id(&source.pair.subscription);
            let reading = snapshot
                .readings
                .get(&source.pair)
                .copied()
                .unwrap_or(ReadingState::Missing);
            let mut source_machines: Vec<LimitMachineView> = source
                .machines
                .iter()
                .filter_map(|machine_id| snapshot.machines.get(machine_id))
                .map(|machine| LimitMachineView {
                    id: machine.id,
                    name: machine.name.clone(),
                })
                .collect();
            source_machines.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
            let label = subscription
                .map(|item| item.label.to_owned())
                .unwrap_or_else(|| source.pair.subscription.clone());
            let short = subscription
                .map(|item| item.short_label.to_owned())
                .unwrap_or_else(|| source.pair.subscription.clone());
            let summary = match reading {
                ReadingState::Observed => format!(
                    "{}: показания есть",
                    pair_display(&source.pair.subscription, &source.pair.account)
                ),
                ReadingState::Missing => format!(
                    "{}: показаний пока нет",
                    pair_display(&source.pair.subscription, &source.pair.account)
                ),
            };
            LimitSourcePairView {
                subscription: source.pair.subscription.clone(),
                subscription_label: label,
                short_label: short,
                account: source.pair.account.clone(),
                machines: source_machines,
                readings: reading.into(),
                summary,
            }
        })
        .collect();
    sources.sort_by(|a, b| {
        subscription_order(&a.subscription)
            .cmp(&subscription_order(&b.subscription))
            .then(a.subscription.cmp(&b.subscription))
            .then(a.account.cmp(&b.account))
    });

    let mut ordered_harnesses: Vec<_> = snapshot.harnesses.values().collect();
    ordered_harnesses.sort_by(|a, b| {
        let ma = snapshot.machines.get(&a.machine_id);
        let mb = snapshot.machines.get(&b.machine_id);
        let ma_name = ma.map(|m| m.name.as_str()).unwrap_or("");
        let mb_name = mb.map(|m| m.name.as_str()).unwrap_or("");
        ma_name
            .cmp(mb_name)
            .then(a.machine_id.cmp(&b.machine_id))
            .then(a.harness.cmp(&b.harness))
    });
    let mut consumers = Vec::new();
    let mut legacy = Vec::new();
    for harness in ordered_harnesses {
        let machine = snapshot.machines.get(&harness.machine_id);
        let Some(machine) = machine else {
            continue;
        };
        let mut grouped: BTreeMap<ProviderGroup, Vec<String>> = BTreeMap::new();
        let mut sorted_models = harness.models.clone();
        sorted_models.sort();
        for model in &sorted_models {
            match quota_identity::binding_group_for_model(&harness.harness, model) {
                Ok(group) => grouped.entry(group).or_default().push(model.clone()),
                Err(_) => {
                    let identity = resolve(
                        snapshot,
                        &quota_identity::ResolveQuery {
                            owner_id,
                            machine_id: harness.machine_id,
                            harness: &harness.harness,
                            model,
                            evidence: ModelEvidence::Confirmed,
                        },
                    );
                    legacy.push(LimitLegacyModelView {
                        machine_id: harness.machine_id,
                        machine_name: machine.name.clone(),
                        harness: harness.harness.clone(),
                        model: model.clone(),
                        resolution: resolution_view(&identity),
                    });
                }
            }
        }
        if !quota_identity::is_multi_provider_harness(&harness.harness) {
            grouped.entry(ProviderGroup::Native).or_default();
        }
        let account = if canterlot_proto::limits::valid_account(&harness.account) {
            harness.account.clone()
        } else {
            canterlot_proto::limits::OWNER_ACCOUNT.to_owned()
        };
        for (group, mut models) in grouped {
            models.sort();
            models.dedup();
            let Ok(key) = BindingKey::new(harness.machine_id, &harness.harness, group.clone())
            else {
                continue;
            };
            let model_views: Vec<LimitSourceModelView> = models
                .iter()
                .map(|model| {
                    let identity = resolve(
                        snapshot,
                        &quota_identity::ResolveQuery {
                            owner_id,
                            machine_id: harness.machine_id,
                            harness: &harness.harness,
                            model,
                            evidence: ModelEvidence::Confirmed,
                        },
                    );
                    LimitSourceModelView {
                        model: model.clone(),
                        resolution: resolution_view(&identity),
                    }
                })
                .collect();
            let mut offered_pairs: Vec<QuotaPair> = snapshot.offered_pairs();
            offered_pairs.sort_by(|a, b| {
                subscription_order(&a.subscription)
                    .cmp(&subscription_order(&b.subscription))
                    .then(a.subscription.cmp(&b.subscription))
                    .then(a.account.cmp(&b.account))
            });
            let mut options = Vec::new();
            for pair in offered_pairs {
                let target = BindingTarget::Pair(pair);
                if validate_target(snapshot, &key, &target).is_ok() {
                    options.push(target_view(&target));
                }
            }
            let outside = BindingTarget::Outside;
            let allows_outside = validate_target(snapshot, &key, &outside).is_ok();
            if allows_outside {
                options.push(target_view(&outside));
            }
            consumers.push(LimitSourceConsumerView {
                machine_id: harness.machine_id,
                machine_name: machine.name.clone(),
                harness: harness.harness.clone(),
                group: ProviderGroupView::from_group(&group),
                physical: LimitPhysicalView {
                    provider: harness.provider.clone(),
                    account: account.clone(),
                },
                models: model_views,
                options,
                allows_outside,
                rule_revision: snapshot.overrides.get(&key).map(|rule| rule.revision),
            });
        }
    }
    legacy.sort_by(|a, b| {
        a.machine_name
            .cmp(&b.machine_name)
            .then(a.machine_id.cmp(&b.machine_id))
            .then(a.harness.cmp(&b.harness))
            .then(a.model.cmp(&b.model))
    });

    let views = binding_views(snapshot);
    let missing_machines: Vec<Uuid> = views
        .iter()
        .map(|view| view.key.machine_id)
        .filter(|machine_id| !snapshot.machines.contains_key(machine_id))
        .collect();
    let machine_owners: BTreeMap<Uuid, Uuid> = if missing_machines.is_empty() {
        BTreeMap::new()
    } else {
        sqlx::query_as::<_, (Uuid, Uuid)>("select id, owner_id from machines where id = any($1)")
            .bind(&missing_machines)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect()
    };
    let mut rules = Vec::new();
    for view in views {
        let machine_name = snapshot
            .machines
            .get(&view.key.machine_id)
            .map(|machine| machine.name.clone());
        let availability = match view.availability {
            BindingAvailability::Available => LimitBindingAvailabilityView::Available,
            BindingAvailability::OrphanedKey => LimitBindingAvailabilityView::OrphanedKey,
            BindingAvailability::OrphanedTarget => LimitBindingAvailabilityView::OrphanedTarget,
            BindingAvailability::InvalidNativeTarget => {
                LimitBindingAvailabilityView::InvalidNativeTarget
            }
        };
        let orphaned = view.availability != BindingAvailability::Available;
        let reset_allowed = machine_name.is_some()
            || machine_owners
                .get(&view.key.machine_id)
                .is_none_or(|owner| *owner == owner_id);
        let target = target_view(&view.target);
        let summary = match availability {
            LimitBindingAvailabilityView::Available => match &target {
                LimitSourceTargetView::Pair {
                    subscription_label,
                    account,
                    ..
                } => format!(
                    "Ручная привязка ведёт на {subscription_label}@{account} (ревизия {})",
                    view.revision
                ),
                LimitSourceTargetView::Outside => format!(
                    "Ручная привязка выводит вне подписки (ревизия {})",
                    view.revision
                ),
            },
            LimitBindingAvailabilityView::OrphanedKey => {
                "Ключ больше нет в каталоге машины: правило сохранено и может быть сброшено"
                    .to_owned()
            }
            LimitBindingAvailabilityView::OrphanedTarget => {
                "Цель правила больше не предлагается: правило сохранено и может быть сброшено"
                    .to_owned()
            }
            LimitBindingAvailabilityView::InvalidNativeTarget => {
                "Правило пытается отвязать или перенаправить нативный источник; сбросьте его"
                    .to_owned()
            }
        };
        rules.push(LimitSourceRuleView {
            machine_id: view.key.machine_id,
            machine_name,
            harness: view.key.harness.clone(),
            group: ProviderGroupView::from_group(&view.key.group),
            target,
            revision: view.revision,
            availability,
            orphaned,
            reset_allowed,
            summary,
        });
    }
    rules.sort_by(|a, b| {
        a.machine_name
            .cmp(&b.machine_name)
            .then(a.machine_id.cmp(&b.machine_id))
            .then(a.harness.cmp(&b.harness))
            .then(a.group_key().cmp(&b.group_key()))
    });
    Ok(LimitSourcesView {
        revision: snapshot.binding_revision,
        machines,
        sources,
        consumers,
        legacy,
        rules,
        notice: OWNER_NOTICE.to_owned(),
    })
}

impl LimitSourceRuleView {
    fn group_key(&self) -> (u8, &str) {
        match &self.group {
            ProviderGroupView::Native => (0, ""),
            ProviderGroupView::Prefix { prefix } => (1, prefix.as_str()),
        }
    }
}

pub async fn view_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<LimitSourcesView, sqlx::Error> {
    let snapshot = load_snapshot_in_tx(&mut *conn, owner_id).await?;
    view_with_snapshot(conn, owner_id, &snapshot).await
}

pub async fn view(pool: &PgPool, owner_id: Uuid) -> Result<LimitSourcesView, sqlx::Error> {
    let mut tx = db::begin_with(pool, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
    let view = view_in_tx(&mut tx, owner_id).await?;
    tx.commit().await?;
    Ok(view)
}

pub async fn preview(
    pool: &PgPool,
    owner_id: Uuid,
    body: &LimitSourcesPreviewBody,
) -> Result<LimitSourcesPreviewView, LimitSourcesError> {
    let mut tx = db::begin_with(pool, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
    let view = preview_in_tx(&mut tx, owner_id, body).await?;
    tx.commit().await?;
    Ok(view)
}

async fn lock_binding_providers_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    providers: &BTreeSet<(String, String)>,
) -> Result<BTreeSet<(String, String)>, sqlx::Error> {
    if providers.is_empty() {
        return Ok(BTreeSet::new());
    }
    for _ in 0..4 {
        let mut savepoint = conn.begin().await?; // db::begin: savepoint
        let mut locked = BTreeSet::new();
        for (provider, account) in providers {
            if crate::limits::lock_provider_existing(&mut savepoint, provider, account).await? {
                locked.insert((provider.clone(), account.clone()));
            }
        }
        crate::limits::lock_limit_pair_advisories_in_tx(&mut savepoint, owner_id, providers)
            .await?;
        let mut stable = true;
        for (provider, account) in providers {
            let exists: bool = sqlx::query_scalar(
                "select exists(select 1 from provider_limits where provider=$1 and account=$2)",
            )
            .bind(provider)
            .bind(account)
            .fetch_one(&mut *savepoint)
            .await?;
            if exists && !locked.contains(&(provider.clone(), account.clone())) {
                stable = false;
                break;
            }
        }
        if stable {
            savepoint.commit().await?;
            return Ok(locked);
        }
        savepoint.rollback().await?;
    }
    Err(sqlx::Error::Protocol(crunch::BINDING_SCOPE_BUSY.to_owned()))
}

fn binding_write_error(error: sqlx::Error, current_revision: i64) -> LimitSourcesError {
    match error {
        sqlx::Error::Protocol(ref message)
            if matches!(
                message.as_str(),
                crunch::BINDING_SCOPE_BUSY | crunch::MODEL_PAIR_BUSY
            ) =>
        {
            LimitSourcesError::Conflict { current_revision }
        }
        other => LimitSourcesError::from(other),
    }
}

pub async fn apply_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    body: &LimitSourcesPutBody,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<(LimitSourcesView, Vec<Uuid>), LimitSourcesError> {
    lock_owner(&mut *conn, owner_id).await?;
    let snapshot = load_snapshot_in_tx(&mut *conn, owner_id).await?;
    if body.revision != snapshot.binding_revision {
        return Err(LimitSourcesError::Conflict {
            current_revision: snapshot.binding_revision,
        });
    }
    let initial = preview_with_snapshot_mode(
        &mut *conn,
        owner_id,
        &snapshot,
        body.revision,
        &body.key,
        &body.action,
        false,
    )
    .await?;
    if initial.preview_id != body.preview_id {
        return Err(LimitSourcesError::Conflict {
            current_revision: snapshot.binding_revision,
        });
    }
    let prepared = prepare_binding(
        &mut *conn,
        owner_id,
        &snapshot,
        &body.key,
        &body.action,
        true,
    )
    .await?;
    let key = prepared.key.clone();
    if prepared.no_op {
        let view = view_in_tx(&mut *conn, owner_id).await?;
        return Ok((view, Vec::new()));
    }
    // Захват в общем порядке: владелец уже взят, затем существующие строки пар и
    // per-pair advisory (первое наблюдение отсутствующей пары не создаёт строку),
    // advisory группы привязки для переходов вне подписки, затем очереди и
    // задания пробуждения кандидатов. Чужие разговоры того же харнесса не
    // запираются: переход в редактируемую группу сериализуется или получает
    // временный отказ, а после замков набор кандидатов перепроверяется.
    let scope_before =
        crunch::binding_reconcile_scope_in_tx(&mut *conn, owner_id, &snapshot, &key).await?;
    let scope_after = crunch::binding_reconcile_scope_in_tx(
        &mut *conn,
        owner_id,
        &prepared.proposed_snapshot,
        &key,
    )
    .await?;
    let mut providers: BTreeSet<(String, String)> =
        scope_before.providers.iter().cloned().collect();
    providers.extend(scope_after.providers.iter().cloned());
    let locked_providers = lock_binding_providers_in_tx(&mut *conn, owner_id, &providers)
        .await
        .map_err(|error| binding_write_error(error, snapshot.binding_revision))?;
    crunch::lock_binding_group_advisory_in_tx(
        &mut *conn,
        owner_id,
        key.machine_id,
        &key.harness,
        &key.group,
    )
    .await?;
    let scope_old_now =
        crunch::binding_reconcile_scope_in_tx(&mut *conn, owner_id, &snapshot, &key).await?;
    let scope_new_now = crunch::binding_reconcile_scope_in_tx(
        &mut *conn,
        owner_id,
        &prepared.proposed_snapshot,
        &key,
    )
    .await?;
    let now_providers: BTreeSet<(String, String)> = scope_old_now
        .providers
        .iter()
        .chain(scope_new_now.providers.iter())
        .cloned()
        .collect();
    if !now_providers.is_subset(&providers) {
        return Err(LimitSourcesError::Conflict {
            current_revision: snapshot.binding_revision,
        });
    }
    let conversation_ids: BTreeSet<Uuid> = scope_old_now
        .conversation_ids
        .iter()
        .chain(scope_new_now.conversation_ids.iter())
        .copied()
        .collect();
    let ids: Vec<Uuid> = conversation_ids.iter().copied().collect();
    if !ids.is_empty() {
        let _queues = crunch::lock_queues(&mut *conn, &ids).await?;
        let total: i64 = sqlx::query_scalar(
            "select count(*) from scheduled_jobs
              where conversation_id=any($1) and kind='wake' and state='pending'",
        )
        .bind(&ids)
        .fetch_one(&mut *conn)
        .await?;
        let locked: Vec<Uuid> = sqlx::query_scalar(
            "select id from scheduled_jobs
              where conversation_id=any($1) and kind='wake' and state='pending'
              order by id for update skip locked",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?;
        if locked.len() as i64 != total {
            return Err(LimitSourcesError::Conflict {
                current_revision: snapshot.binding_revision,
            });
        }
    }
    let scope_old_checked =
        crunch::binding_reconcile_scope_in_tx(&mut *conn, owner_id, &snapshot, &key).await?;
    let scope_new_checked = crunch::binding_reconcile_scope_in_tx(
        &mut *conn,
        owner_id,
        &prepared.proposed_snapshot,
        &key,
    )
    .await?;
    let checked_ids: BTreeSet<Uuid> = scope_old_checked
        .conversation_ids
        .iter()
        .chain(scope_new_checked.conversation_ids.iter())
        .copied()
        .collect();
    let checked_providers: BTreeSet<(String, String)> = scope_old_checked
        .providers
        .iter()
        .chain(scope_new_checked.providers.iter())
        .cloned()
        .collect();
    if checked_ids != conversation_ids || !checked_providers.is_subset(&providers) {
        return Err(LimitSourcesError::Conflict {
            current_revision: snapshot.binding_revision,
        });
    }
    let preview = preview_with_snapshot(
        &mut *conn,
        owner_id,
        &snapshot,
        body.revision,
        &body.key,
        &body.action,
    )
    .await?;
    if preview.preview_id != body.preview_id {
        return Err(LimitSourcesError::Conflict {
            current_revision: snapshot.binding_revision,
        });
    }
    let checked = crunch::CheckedBindingScope {
        conversation_ids: checked_ids,
        providers: checked_providers,
        locked_providers,
    };
    match &body.action {
        LimitSourceAction::Auto => {
            quota_store::reset_override_in_tx(&mut *conn, owner_id, &key, body.revision).await?;
        }
        LimitSourceAction::Pair { .. } | LimitSourceAction::Outside => {
            let target = prepared
                .target
                .clone()
                .ok_or(LimitSourcesError::InvalidAction("missing_target"))?;
            quota_store::set_override_in_tx(&mut *conn, owner_id, &key, &target, body.revision)
                .await?;
        }
    }
    let affected = crunch::reconcile_binding_change_checked_in_tx(
        &mut *conn,
        owner_id,
        &key,
        now,
        correlation_id,
        &checked,
    )
    .await
    .map_err(|error| binding_write_error(error, snapshot.binding_revision))?;
    let view = view_in_tx(&mut *conn, owner_id).await?;
    Ok((view, affected))
}

/// Проверка принадлежности машины нужна и тестам/предпросмотру; держим её рядом с сервисом.
pub async fn machine_owned_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
) -> Result<bool, sqlx::Error> {
    owned_machine_check(conn, owner_id, machine_id).await
}
