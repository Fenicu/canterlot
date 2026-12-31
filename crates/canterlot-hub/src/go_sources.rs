//! Владельческий обзор источников OpenCode Go, политика пары и явный перевод
//! старого входа или новой пары в именованный режим. Чтение не пишет; записи
//! идут через существующие функции `go_policy` и `quota_lifecycle` в транзакции
//! вызывающего с проверкой ревизий и свидетельства внутри транзакции.

use std::collections::{BTreeMap, BTreeSet};

use canterlot_proto::limits::valid_account;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::config::LimitsConfig;
use crate::go_native_approval::choices::{self, GoNativeChoice};
use crate::go_native_approval::{
    ApprovalError,
    owner::{self, GoNativePairView},
};
use crate::go_policy::{self, GoPolicyError};
use crate::go_usage::{self, WindowStatus};
use crate::quota_identity::QuotaPair;
use crate::quota_lifecycle::{
    self, ConversionConfirmation, FreshPairConfirmation, GO_SUBSCRIPTION, LegacyFreeScope,
    PairConfirmationExpectation, QuotaLifecycleError,
};

pub mod legacy_polling;
mod recovery;

const NOTICE: &str = "Обзор показывает проверенные объявления и режим пары; он не содержит ключей, путей профилей и не разрешает запуск сам по себе. Права пары и стоимость хода Авто меняет только владелец.";

#[derive(Debug, thiserror::Error)]
pub enum GoSourcesError {
    #[error("invalid go source request: {0}")]
    Invalid(&'static str),
    #[error("go source not found")]
    NotFound,
    #[error("go source conflict: {0}")]
    Conflict(&'static str),
    #[error("go source confirmation is stale: {0}")]
    Stale(&'static str),
    #[error("go source revision conflict: {0}")]
    RevisionConflict(i64),
    #[error(transparent)]
    Policy(GoPolicyError),
    #[error(transparent)]
    Lifecycle(QuotaLifecycleError),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

impl From<QuotaLifecycleError> for GoSourcesError {
    fn from(error: QuotaLifecycleError) -> Self {
        match error {
            QuotaLifecycleError::Invalid(reason) => Self::Invalid(reason),
            QuotaLifecycleError::Conflict(reason) => Self::Conflict(reason),
            QuotaLifecycleError::ConfirmationStale(reason) => Self::Stale(reason),
            QuotaLifecycleError::SnapshotRejected(reason) => Self::Stale(reason),
            QuotaLifecycleError::NoSuccessfulPoll => Self::Stale("snapshot_missing"),
            QuotaLifecycleError::AmbiguousLegacyFree => Self::Conflict("ambiguous_legacy_free"),
            QuotaLifecycleError::Db(error) => Self::Db(error),
        }
    }
}

impl From<GoPolicyError> for GoSourcesError {
    fn from(error: GoPolicyError) -> Self {
        match error {
            GoPolicyError::Invalid(reason) => Self::Invalid(reason),
            GoPolicyError::Conflict(revision) => Self::RevisionConflict(revision),
            other => Self::Policy(other),
        }
    }
}

fn wire_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn parse_wire_time(value: &str) -> Result<DateTime<Utc>, GoSourcesError> {
    DateTime::parse_from_rfc3339(value)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|_| GoSourcesError::Invalid("timestamp"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoAccountStatus {
    Ready,
    Conflicted,
    Missing,
    Stale,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoAccountBlockerView {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoAccountPermissionsView {
    pub auto_enabled: bool,
    pub delegates_allowed: bool,
    pub revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoTurnCostView {
    pub turn_cost: u8,
    pub revision: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoPairLifecycleMode {
    Legacy,
    Named,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoPairLifecycleView {
    pub mode: GoPairLifecycleMode,
    pub origin: Option<String>,
    pub polling_machine_id: Option<Uuid>,
    pub polling_machine_name: Option<String>,
    pub converted_at: Option<String>,
    pub updated_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoDeclaredSourceView {
    pub machine_id: Uuid,
    pub machine_name: String,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
    pub source_state: String,
    pub account_revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoModelEffortView {
    pub model: String,
    pub efforts: Vec<String>,
    pub default_effort: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoConsumerView {
    pub machine_id: Uuid,
    pub machine_name: String,
    pub harness: String,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
    pub account_revision: i64,
    pub catalog_state: String,
    pub catalog_generation: i64,
    pub models: Vec<GoModelEffortView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoLegacyScopeView {
    pub machine_id: Uuid,
    pub machine_name: Option<String>,
    pub harness: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoPollFailureView {
    NoKey,
    Unauthorized,
    AccessNotConfirmed,
    RateLimited,
    Unavailable,
    InvalidResponse,
    BindingConflict,
}

const POLL_FAILURE_CODES: &[(&str, GoPollFailureView)] = &[
    ("wire_invalid_key", GoPollFailureView::NoKey),
    ("wire_unauthorized", GoPollFailureView::Unauthorized),
    (
        "wire_access_not_confirmed",
        GoPollFailureView::AccessNotConfirmed,
    ),
    ("wire_rate_limited", GoPollFailureView::RateLimited),
    ("wire_invalid_response", GoPollFailureView::InvalidResponse),
    ("invalid_result", GoPollFailureView::InvalidResponse),
    ("invalid_timing", GoPollFailureView::InvalidResponse),
    (
        "fetched_before_poll_start",
        GoPollFailureView::InvalidResponse,
    ),
    (
        "fetched_after_hub_receipt",
        GoPollFailureView::InvalidResponse,
    ),
    ("reset_not_future", GoPollFailureView::InvalidResponse),
    (
        "reset_expired_at_receipt",
        GoPollFailureView::InvalidResponse,
    ),
    ("reset_horizon_too_far", GoPollFailureView::InvalidResponse),
    ("wire_duplicate", GoPollFailureView::InvalidResponse),
    ("wire_source_changed", GoPollFailureView::BindingConflict),
    ("wire_source_linked", GoPollFailureView::BindingConflict),
    (
        "wire_source_overpermissive",
        GoPollFailureView::BindingConflict,
    ),
    ("wire_profile_not_found", GoPollFailureView::BindingConflict),
    ("wire_revision_stale", GoPollFailureView::BindingConflict),
    ("wire_source_missing", GoPollFailureView::BindingConflict),
    ("wire_account_invalid", GoPollFailureView::BindingConflict),
    ("wire_state_invalid", GoPollFailureView::BindingConflict),
    ("connection_replaced", GoPollFailureView::BindingConflict),
    ("source_changed", GoPollFailureView::BindingConflict),
];

fn poll_failure(code: &str) -> GoPollFailureView {
    POLL_FAILURE_CODES
        .iter()
        .find_map(|&(known, failure)| (known == code).then_some(failure))
        .unwrap_or(GoPollFailureView::Unavailable)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoWindowStatusView {
    Ok,
    RateLimited,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoWindowView {
    pub used_permille: u16,
    pub resets_at: Option<String>,
    pub observed_at: String,
    pub status: Option<GoWindowStatusView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoAccountWindowsView {
    pub five_hour: Option<GoWindowView>,
    pub weekly: Option<GoWindowView>,
    pub monthly: Option<GoWindowView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoAccountPollView {
    pub started_at: Option<String>,
    pub fetched_at: Option<String>,
    pub received_at: Option<String>,
    /// Возраст последнего успешного снимка по часам хаба, секунды.
    pub age_seconds: Option<i64>,
    pub last_failure_at: Option<String>,
    pub last_failure: Option<GoPollFailureView>,
    pub retry_after_seconds: Option<u32>,
    pub in_flight: bool,
    pub last_good_retained: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoAccountEvidenceView {
    None,
    Trial,
    Published,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoAccountView {
    pub account: String,
    pub status: GoAccountStatus,
    pub evidence: GoAccountEvidenceView,
    pub blockers: Vec<GoAccountBlockerView>,
    pub permissions: GoAccountPermissionsView,
    pub lifecycle: GoPairLifecycleView,
    pub sources: Vec<GoDeclaredSourceView>,
    pub consumers: Vec<GoConsumerView>,
    pub legacy_scopes: Vec<GoLegacyScopeView>,
    pub windows: Option<GoAccountWindowsView>,
    pub poll: GoAccountPollView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoAccountsView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_polling: Option<legacy_polling::GoLegacyPolling>,
    pub turn_cost: GoTurnCostView,
    pub accounts: Vec<GoAccountView>,
    /// Только GET при открытом выпускном рубильнике нативного запуска.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_choices: Option<Vec<GoNativeChoice>>,
    /// Предпросмотры профилей и сохранённые решения доступны только владельцу.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_pairs: Option<Vec<GoNativePairView>>,
    /// Хаб принимает явное создание по отдельному маршруту при открытом рубильнике.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_start_available: Option<bool>,
    pub notice: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoAccountPermissionsBody {
    pub auto_enabled: bool,
    pub delegates_allowed: bool,
    pub base_revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoTurnCostBody {
    pub turn_cost: i16,
    pub base_revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoConversionExpectedView {
    pub polling_machine_id: Uuid,
    pub legacy_scopes: Vec<GoLegacyScopeView>,
    pub lifecycle_updated_at: Option<String>,
    pub source_profile_id: Option<Uuid>,
    pub source_binding_revision: Option<Uuid>,
    pub source_account_revision: Option<i64>,
    pub snapshot_attempt: Option<u64>,
    pub snapshot_hub_started_at: Option<String>,
    pub launches: Vec<GoCatalogExpectationView>,
    pub permission_revision: i64,
    pub turn_cost_revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoCatalogExpectationView {
    pub harness: String,
    pub generation: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GoConversionKind {
    Fresh,
    Conversion,
    Recovery,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoConversionPreviewBody {
    pub kind: GoConversionKind,
    pub account: String,
    pub polling_machine_id: Uuid,
    #[serde(default)]
    pub legacy_scopes: Vec<GoLegacyScopeView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoConversionAffectedChatView {
    pub conversation_id: Uuid,
    pub title: String,
    pub machine_id: Uuid,
    pub machine_name: Option<String>,
    pub harness: String,
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoConversionAffectedRuleView {
    pub machine_id: Uuid,
    pub harness: String,
    pub group_kind: String,
    pub provider_group: String,
    pub target_kind: String,
    pub target_subscription: Option<String>,
    pub target_account: Option<String>,
    pub revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoConversionAffectedScheduleView {
    pub schedule_id: Uuid,
    pub name: String,
    pub enabled: bool,
    pub revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoConversionAffectedView {
    pub chats: Vec<GoConversionAffectedChatView>,
    pub rules: Vec<GoConversionAffectedRuleView>,
    pub schedules: Vec<GoConversionAffectedScheduleView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoConversionPreviewView {
    pub preview_id: String,
    pub confirmation_id: Uuid,
    pub kind: GoConversionKind,
    pub account: String,
    pub status: GoAccountStatus,
    pub blockers: Vec<GoAccountBlockerView>,
    pub polling_machine_id: Uuid,
    pub polling_machine_name: Option<String>,
    pub legacy_scopes: Vec<GoLegacyScopeView>,
    pub required_legacy_scopes: Vec<GoLegacyScopeView>,
    pub expected: GoConversionExpectedView,
    pub affected: GoConversionAffectedView,
    pub notice: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct GoConversionConfirmBody {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub same_subscription: bool,
    pub preview_id: String,
    pub confirmation_id: Uuid,
    pub kind: GoConversionKind,
    pub account: String,
    pub expected: GoConversionExpectedView,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Blocker {
    code: &'static str,
    message: String,
    machine_id: Option<Uuid>,
    harness: Option<String>,
}

impl Blocker {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            machine_id: None,
            harness: None,
        }
    }

    fn scoped(
        code: &'static str,
        message: impl Into<String>,
        machine_id: Uuid,
        harness: Option<String>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            machine_id: Some(machine_id),
            harness,
        }
    }

    fn view(&self) -> GoAccountBlockerView {
        GoAccountBlockerView {
            code: self.code.to_owned(),
            message: self.message.clone(),
            machine_id: self.machine_id,
            harness: self.harness.clone(),
        }
    }
}

fn push_blocker(
    blockers: &mut Vec<Blocker>,
    flag: &mut bool,
    code: &'static str,
    message: String,
    machine: Option<Uuid>,
    harness: Option<String>,
) {
    *flag = true;
    blockers.push(Blocker {
        code,
        message,
        machine_id: machine,
        harness,
    });
}

async fn machine_names_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<BTreeMap<Uuid, String>, sqlx::Error> {
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("select id, name from machines where owner_id=$1 order by id")
            .bind(owner_id)
            .fetch_all(&mut *conn)
            .await?;
    Ok(rows.into_iter().collect())
}

fn scope_views(
    scopes: &[LegacyFreeScope],
    names: &BTreeMap<Uuid, String>,
) -> Vec<GoLegacyScopeView> {
    let mut out: Vec<GoLegacyScopeView> = scopes
        .iter()
        .map(|scope| GoLegacyScopeView {
            machine_id: scope.machine_id,
            machine_name: names.get(&scope.machine_id).cloned(),
            harness: scope.harness.clone(),
        })
        .collect();
    out.sort_by(|left, right| {
        left.machine_id
            .as_bytes()
            .cmp(right.machine_id.as_bytes())
            .then_with(|| left.harness.as_bytes().cmp(right.harness.as_bytes()))
    });
    out.dedup_by(|left, right| {
        left.machine_id == right.machine_id && left.harness == right.harness
    });
    out
}

fn parse_scopes(scopes: &[GoLegacyScopeView]) -> Result<Vec<LegacyFreeScope>, GoSourcesError> {
    let mut out = Vec::with_capacity(scopes.len());
    for scope in scopes {
        if scope.machine_id.is_nil() || !crate::quota_identity::valid_harness(&scope.harness) {
            return Err(GoSourcesError::Invalid("legacy_scope"));
        }
        out.push(LegacyFreeScope {
            machine_id: scope.machine_id,
            harness: scope.harness.clone(),
        });
    }
    out.sort_by(|left, right| {
        left.machine_id
            .as_bytes()
            .cmp(right.machine_id.as_bytes())
            .then_with(|| left.harness.as_bytes().cmp(right.harness.as_bytes()))
    });
    out.dedup();
    Ok(out)
}

pub(crate) type NativeCatalog<'a> = Option<(&'a crate::session::Registry, Uuid)>;

type LifecycleRow = (
    String,
    String,
    Option<Uuid>,
    Option<DateTime<Utc>>,
    DateTime<Utc>,
);
type RuleRow = (
    Uuid,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    i64,
);

async fn owner_accounts_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<BTreeSet<String>, sqlx::Error> {
    let mut accounts: BTreeSet<String> = BTreeSet::new();
    let declared: Vec<String> = sqlx::query_scalar(
        "select distinct s.account from go_profile_sources s join machines m on m.id=s.machine_id where m.owner_id=$1",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    accounts.extend(declared);
    let launches: Vec<String> = sqlx::query_scalar(
        "select distinct l.account from go_launch_declarations l join machines m on m.id=l.machine_id where m.owner_id=$1",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    accounts.extend(launches);
    let lifecycle: Vec<String> = sqlx::query_scalar(
        "select account from quota_pair_lifecycle where owner_id=$1 and provider='opencode'",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    accounts.extend(lifecycle);
    let polled: Vec<String> = sqlx::query_scalar(
        "select account from go_usage_poll_state where owner_id=$1 and provider='opencode'",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    accounts.extend(polled);
    let permissions: Vec<String> = sqlx::query_scalar(
        "select account from go_account_permissions where owner_id=$1 and provider='opencode'",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    accounts.extend(permissions);
    let offered = crate::limits::offerings(&mut *conn, Some(owner_id), None).await?;
    accounts.extend(
        offered
            .into_iter()
            .filter(|item| item.provider == GO_SUBSCRIPTION && valid_account(&item.account))
            .map(|item| item.account),
    );
    Ok(accounts)
}

pub(crate) async fn account_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
) -> Result<Option<GoAccountView>, GoSourcesError> {
    if owner_id.is_nil() || !valid_account(account) {
        return Ok(None);
    }
    let accounts = owner_accounts_in_tx(&mut *conn, owner_id).await?;
    if !accounts.contains(account) {
        return Ok(None);
    }
    let names = machine_names_in_tx(&mut *conn, owner_id).await?;
    let (view, _) = account_view_in_tx(conn, owner_id, account, now, &names, limits, None).await?;
    Ok(Some(view))
}

pub(crate) async fn inventory_in_tx(
    conn: &mut PgConnection,
    native: NativeCatalog<'_>,
    owner_id: Uuid,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
) -> Result<GoAccountsView, GoSourcesError> {
    if owner_id.is_nil() {
        return Err(GoSourcesError::Invalid("owner_id"));
    }
    let turn_cost = go_policy::load_turn_cost_in_tx(&mut *conn, owner_id).await?;
    let names = machine_names_in_tx(&mut *conn, owner_id).await?;
    let accounts = owner_accounts_in_tx(&mut *conn, owner_id).await?;
    let mut out = Vec::new();
    let mut readings = BTreeMap::new();
    for account in accounts {
        if !valid_account(&account) {
            continue;
        }
        let (view, reading) =
            account_view_in_tx(conn, owner_id, &account, now, &names, limits, native).await?;
        out.push(view);
        if native.is_some()
            && let Some(reading) = reading
        {
            readings.insert(account, reading);
        }
    }
    let native_choices = match native {
        Some((registry, restore)) => {
            Some(choices::inventory_in_tx(conn, registry, owner_id, restore, &readings).await?)
        }
        None => None,
    };
    Ok(GoAccountsView {
        legacy_polling: None,
        native_choices,
        native_pairs: None,
        native_start_available: native.map(|_| true),
        turn_cost: GoTurnCostView {
            turn_cost: turn_cost.turn_cost,
            revision: turn_cost.revision,
        },
        accounts: out,
        notice: NOTICE.to_owned(),
    })
}

async fn account_view_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    now: DateTime<Utc>,
    names: &BTreeMap<Uuid, String>,
    limits: &LimitsConfig,
    native: NativeCatalog<'_>,
) -> Result<(GoAccountView, Option<quota_lifecycle::CurrentGoSnapshot>), GoSourcesError> {
    let permission = go_policy::load_account_permissions_in_tx(&mut *conn, owner_id, account)
        .await
        .map_err(|_| GoSourcesError::Invalid("account_permissions"))?;
    let source_rows: Vec<(Uuid, Uuid, Uuid, String, i64)> = sqlx::query_as(
        "select s.machine_id, s.profile_id, s.binding_revision, s.source_state, s.account_revision
           from go_profile_sources s
           join machines m on m.id=s.machine_id
          where m.owner_id=$1 and s.account=$2
          order by s.machine_id",
    )
    .bind(owner_id)
    .bind(account)
    .fetch_all(&mut *conn)
    .await?;
    let sources: Vec<GoDeclaredSourceView> = source_rows
        .iter()
        .map(
            |(machine_id, profile_id, binding_revision, state, account_revision)| {
                GoDeclaredSourceView {
                    machine_id: *machine_id,
                    machine_name: names.get(machine_id).cloned().unwrap_or_default(),
                    profile_id: *profile_id,
                    binding_revision: *binding_revision,
                    source_state: state.clone(),
                    account_revision: *account_revision,
                }
            },
        )
        .collect();
    let launch_rows: Vec<(Uuid, String, Uuid, Uuid, i64, String, i64)> = sqlx::query_as(
        "select l.machine_id, l.harness, l.profile_id, l.binding_revision, s.account_revision,
                l.catalog_state, l.catalog_generation
           from go_launch_declarations l
           join go_profile_sources s
             on s.machine_id=l.machine_id and s.account=l.account
            and s.profile_id=l.profile_id and s.binding_revision=l.binding_revision
           join machines m on m.id=l.machine_id
          where m.owner_id=$1 and l.account=$2
          order by l.machine_id, l.harness collate \"C\"",
    )
    .bind(owner_id)
    .bind(account)
    .fetch_all(&mut *conn)
    .await?;
    let mut consumers = Vec::new();
    for (
        machine_id,
        harness,
        profile_id,
        binding_revision,
        account_revision,
        catalog_state,
        catalog_generation,
    ) in launch_rows
    {
        let models: Vec<(String, Vec<String>, String)> = if catalog_state == "ready" {
            sqlx::query_as(
                "select model, efforts, default_effort from go_launch_models
                      where machine_id=$1 and harness=$2 and account=$3 order by model",
            )
            .bind(machine_id)
            .bind(&harness)
            .bind(account)
            .fetch_all(&mut *conn)
            .await?
        } else {
            Vec::new()
        };
        consumers.push(GoConsumerView {
            machine_id,
            machine_name: names.get(&machine_id).cloned().unwrap_or_default(),
            harness,
            profile_id,
            binding_revision,
            account_revision,
            catalog_state,
            catalog_generation,
            models: models
                .into_iter()
                .map(|(model, efforts, default_effort)| GoModelEffortView {
                    model,
                    efforts,
                    default_effort,
                })
                .collect(),
        });
    }
    let lifecycle_row: Option<LifecycleRow> = sqlx::query_as(
        "select mode, origin, polling_machine_id, converted_at, updated_at
               from quota_pair_lifecycle
              where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(owner_id)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    let (mode, origin, polling_machine_id, converted_at, lifecycle_updated_at) = match lifecycle_row
    {
        Some((mode, origin, machine, converted_at, updated_at)) => (
            if mode == "named" {
                GoPairLifecycleMode::Named
            } else {
                GoPairLifecycleMode::Legacy
            },
            Some(origin),
            machine,
            converted_at.map(wire_time),
            Some(wire_time(updated_at)),
        ),
        None => (GoPairLifecycleMode::Legacy, None, None, None, None),
    };
    let polling_machine_name = polling_machine_id.and_then(|id| names.get(&id).cloned());
    let legacy_scope_list =
        quota_lifecycle::legacy_go_scopes_in_tx(&mut *conn, owner_id, account).await?;
    let legacy_scopes = scope_views(&legacy_scope_list, names);
    let state = go_usage::load_poll_state_in_tx(&mut *conn, owner_id, account).await?;
    let snapshot = go_usage::load_latest_snapshot_in_tx(&mut *conn, owner_id, account).await?;
    let mut blockers = Vec::new();
    let mut conflict = false;
    let mut missing = false;
    let mut stale = false;
    if sources.len() > 1 {
        push_blocker(
            &mut blockers,
            &mut conflict,
            "source_conflict",
            format!("Аккаунт объявлен на нескольких машинах: {}", sources.len()),
            None,
            None,
        );
    }
    for source in &sources {
        match source.source_state.as_str() {
            "ready" => {}
            "linked" | "overpermissive" | "invalid" => push_blocker(
                &mut blockers,
                &mut conflict,
                "source_not_ready",
                format!(
                    "Источник на машине {} в состоянии {}",
                    source.machine_name, source.source_state
                ),
                Some(source.machine_id),
                None,
            ),
            _ => push_blocker(
                &mut blockers,
                &mut missing,
                "source_missing",
                format!(
                    "Источник на машине {} в состоянии {}",
                    source.machine_name, source.source_state
                ),
                Some(source.machine_id),
                None,
            ),
        }
    }
    if mode == GoPairLifecycleMode::Named {
        match (polling_machine_id, sources.as_slice()) {
            (Some(machine), [source]) if machine == source.machine_id => {}
            (Some(_), []) => push_blocker(
                &mut blockers,
                &mut missing,
                "source_missing",
                "Именованная пара не имеет объявления источника".to_owned(),
                polling_machine_id,
                None,
            ),
            (Some(machine), _) => push_blocker(
                &mut blockers,
                &mut conflict,
                "polling_machine_conflict",
                "Машина опросчика не совпадает с единственным объявлением источника".to_owned(),
                Some(machine),
                None,
            ),
            (None, _) => push_blocker(
                &mut blockers,
                &mut conflict,
                "polling_machine_missing",
                "У именованной пары не назначена машина опросчика".to_owned(),
                None,
                None,
            ),
        }
    }
    if consumers.is_empty()
        && registration_revision(conn, native, owner_id, account, &sources)
            .await?
            .is_none()
    {
        push_blocker(
            &mut blockers,
            &mut missing,
            "catalog_missing",
            "Нет объявленного доступного запуска пары".to_owned(),
            None,
            None,
        );
    }
    for consumer in &consumers {
        let source = sources
            .iter()
            .find(|source| source.machine_id == consumer.machine_id);
        if source.is_none_or(|source| {
            source.profile_id != consumer.profile_id
                || source.binding_revision != consumer.binding_revision
                || source.account_revision != consumer.account_revision
        }) {
            push_blocker(
                &mut blockers,
                &mut conflict,
                "source_mismatch",
                "Каталог запуска не совпадает с текущей ревизией источника".to_owned(),
                Some(consumer.machine_id),
                Some(consumer.harness.clone()),
            );
        }
        match consumer.catalog_state.as_str() {
            "ready" if !consumer.models.is_empty() => {}
            "stale" => push_blocker(
                &mut blockers,
                &mut stale,
                "catalog_stale",
                "Каталог запуска устарел".to_owned(),
                Some(consumer.machine_id),
                Some(consumer.harness.clone()),
            ),
            "ready" => push_blocker(
                &mut blockers,
                &mut missing,
                "catalog_missing",
                "Каталог запуска пуст".to_owned(),
                Some(consumer.machine_id),
                Some(consumer.harness.clone()),
            ),
            state => push_blocker(
                &mut blockers,
                &mut missing,
                "catalog_missing",
                format!("Каталог запуска в состоянии {state}"),
                Some(consumer.machine_id),
                Some(consumer.harness.clone()),
            ),
        }
    }
    let mapped_legacy: Vec<(Uuid, String)> = sqlx::query_as(
        "select machine_id, harness from quota_pair_legacy_scopes
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(owner_id)
    .bind(account)
    .fetch_all(&mut *conn)
    .await?;
    if mode == GoPairLifecycleMode::Named {
        let wanted: BTreeSet<(Uuid, String)> = mapped_legacy.into_iter().collect();
        let actual: BTreeSet<(Uuid, String)> = legacy_scope_list
            .iter()
            .map(|scope| (scope.machine_id, scope.harness.clone()))
            .collect();
        if wanted != actual {
            push_blocker(
                &mut blockers,
                &mut conflict,
                "legacy_scope_conflict",
                "Старые области пары не совпадают с подтверждёнными".to_owned(),
                None,
                None,
            );
        }
    } else if !legacy_scope_list.is_empty() {
        push_blocker(
            &mut blockers,
            &mut conflict,
            "legacy_source_conflict",
            "Аккаунт уже используется прежним входом Go; нужен явный перевод или другая метка"
                .to_owned(),
            None,
            None,
        );
    }
    if mode == GoPairLifecycleMode::Legacy {
        push_blocker(
            &mut blockers,
            &mut missing,
            "pair_not_named",
            "Пара ещё не переведена в именованный режим; пробный опрос не разрешает выдачу"
                .to_owned(),
            None,
            None,
        );
    }
    let max_age = limits
        .stale_after
        .min(std::time::Duration::from_secs(5 * 60));
    let strict =
        quota_lifecycle::current_go_snapshot_in_tx(&mut *conn, owner_id, account, now, max_age)
            .await?;
    match &strict {
        Ok(_) => {}
        Err(quota_lifecycle::SnapshotReject::Missing)
        | Err(quota_lifecycle::SnapshotReject::SourceMissing) => {
            if mode == GoPairLifecycleMode::Named || !sources.is_empty() {
                push_blocker(
                    &mut blockers,
                    &mut missing,
                    "snapshot_missing",
                    "Нет успешного прямого опроса пары".to_owned(),
                    None,
                    None,
                );
            }
        }
        Err(reason) => {
            push_blocker(
                &mut blockers,
                &mut stale,
                "snapshot_stale",
                format!("Последний снимок пары не допускается: {}", reason.as_str()),
                None,
                None,
            );
        }
    }
    let status = if conflict {
        GoAccountStatus::Conflicted
    } else if missing {
        GoAccountStatus::Missing
    } else if stale {
        GoAccountStatus::Stale
    } else {
        GoAccountStatus::Ready
    };
    let valid_snapshot = snapshot.as_ref().filter(|snapshot| {
        let Some(source) = state.as_ref().and_then(|state| state.source) else {
            return false;
        };
        let Some(state) = state.as_ref() else {
            return false;
        };
        snapshot.machine_id == source.machine_id
            && snapshot.profile_id == source.profile_id
            && snapshot.binding_revision == source.binding_revision
            && state.last_success_attempt == Some(snapshot.attempt)
    });
    let windows = valid_snapshot.map(|snapshot| {
        let map = |window: &go_usage::WindowSnapshot| GoWindowView {
            used_permille: u16::from(window.percent) * 10,
            resets_at: Some(wire_time(window.resets_at)),
            observed_at: wire_time(snapshot.hub_started_at),
            status: Some(match window.status {
                WindowStatus::Ok => GoWindowStatusView::Ok,
                WindowStatus::RateLimited => GoWindowStatusView::RateLimited,
            }),
        };
        GoAccountWindowsView {
            five_hour: Some(map(&snapshot.rolling)),
            weekly: Some(map(&snapshot.weekly)),
            monthly: Some(map(&snapshot.monthly)),
        }
    });
    let failure = state.as_ref().and_then(|state| {
        let failure = state.last_failure.as_ref()?;
        if state
            .last_success_attempt
            .is_some_and(|success| failure.attempt < success)
        {
            return None;
        }
        Some(failure)
    });
    let poll = GoAccountPollView {
        started_at: valid_snapshot.map(|snapshot| wire_time(snapshot.hub_started_at)),
        fetched_at: valid_snapshot.map(|snapshot| wire_time(snapshot.worker_fetched_at)),
        received_at: valid_snapshot.map(|snapshot| wire_time(snapshot.hub_received_at)),
        age_seconds: valid_snapshot.map(|snapshot| {
            now.signed_duration_since(snapshot.hub_started_at)
                .num_seconds()
        }),
        last_failure_at: failure.map(|failure| wire_time(failure.at)),
        last_failure: failure.map(|failure| poll_failure(&failure.code)),
        retry_after_seconds: failure.and_then(|failure| failure.retry_after_seconds),
        in_flight: state
            .as_ref()
            .is_some_and(|state| state.outstanding.is_some()),
        last_good_retained: valid_snapshot.is_some() && failure.is_some(),
    };
    let evidence = match (mode, valid_snapshot.is_some()) {
        (GoPairLifecycleMode::Named, true) => GoAccountEvidenceView::Published,
        (GoPairLifecycleMode::Named, false) => GoAccountEvidenceView::None,
        (GoPairLifecycleMode::Legacy, true) => GoAccountEvidenceView::Trial,
        (GoPairLifecycleMode::Legacy, false) => GoAccountEvidenceView::None,
    };
    let view = GoAccountView {
        account: account.to_owned(),
        status,
        evidence,
        blockers: blockers.into_iter().map(|blocker| blocker.view()).collect(),
        permissions: GoAccountPermissionsView {
            auto_enabled: permission.auto_enabled,
            delegates_allowed: permission.delegates_allowed,
            revision: permission.revision,
        },
        lifecycle: GoPairLifecycleView {
            mode,
            origin,
            polling_machine_id,
            polling_machine_name,
            converted_at,
            updated_at: lifecycle_updated_at,
        },
        sources,
        consumers,
        legacy_scopes,
        windows,
        poll,
    };
    Ok((view, strict.ok()))
}

pub async fn inventory(
    pool: &PgPool,
    owner_id: Uuid,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
) -> Result<GoAccountsView, GoSourcesError> {
    owner_inventory(pool, owner_id, now, limits, None).await
}

pub(crate) async fn owner_inventory(
    pool: &PgPool,
    owner_id: Uuid,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
    native: NativeCatalog<'_>,
) -> Result<GoAccountsView, GoSourcesError> {
    let mut tx =
        crate::db::begin_with(pool, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
    let view = owner_inventory_in_tx(&mut tx, native, owner_id, now, limits).await?;
    tx.commit().await?;
    Ok(view)
}

pub(crate) async fn owner_inventory_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    native: NativeCatalog<'_>,
    owner_id: Uuid,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
) -> Result<GoAccountsView, GoSourcesError> {
    let mut view = inventory_in_tx(tx, native, owner_id, now, limits).await?;
    if let Some((registry, restore)) = native {
        view.native_pairs = Some(
            owner::inventory_in_tx(tx, registry, owner_id, restore, limits)
                .await
                .map_err(|ApprovalError::Db(error)| error)?,
        );
    }
    Ok(view)
}

/// Запись прав пары владельцем с ревизией и идемпотентностью HTTP-слоя.
pub async fn save_permissions_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    body: &GoAccountPermissionsBody,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<GoAccountPermissionsView, GoSourcesError> {
    if owner_id.is_nil() || !valid_account(account) || body.base_revision < 0 {
        return Err(GoSourcesError::Invalid("account_permissions"));
    }
    let saved = go_policy::save_account_permissions_in_tx(
        conn,
        owner_id,
        account,
        body.auto_enabled,
        body.delegates_allowed,
        body.base_revision,
        now,
    )
    .await?;
    crate::limits::emit_pair_invalidated(conn, owner_id, account, correlation_id).await?;
    Ok(GoAccountPermissionsView {
        auto_enabled: saved.auto_enabled,
        delegates_allowed: saved.delegates_allowed,
        revision: saved.revision,
    })
}

pub async fn save_turn_cost_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    body: &GoTurnCostBody,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<GoTurnCostView, GoSourcesError> {
    if owner_id.is_nil() || body.base_revision < 0 {
        return Err(GoSourcesError::Invalid("turn_cost"));
    }
    let saved =
        go_policy::save_turn_cost_in_tx(conn, owner_id, body.turn_cost, body.base_revision, now)
            .await?;
    let pairs = crate::limits::offered_accounts(&mut *conn, owner_id).await?;
    for (provider, account) in pairs {
        if provider == GO_SUBSCRIPTION && valid_account(&account) {
            crate::limits::emit_pair_invalidated(&mut *conn, owner_id, &account, correlation_id)
                .await?;
        }
    }
    Ok(GoTurnCostView {
        turn_cost: saved.turn_cost,
        revision: saved.revision,
    })
}

/// Внутренний снимок предпросмотра: точная форма для `preview_id` и ответа.
struct PreviewBuild {
    recovery_sample: Option<go_usage::PublishedSnapshot>,
    view: GoConversionPreviewView,
    blockers: Vec<Blocker>,
}

struct ExpectedParts<'a> {
    polling_machine_id: Uuid,
    legacy_scopes: &'a [GoLegacyScopeView],
    lifecycle_updated_at: Option<&'a str>,
    source: Option<&'a GoDeclaredSourceView>,
    snapshot: Option<&'a go_usage::PublishedSnapshot>,
    launches: &'a [GoCatalogExpectationView],
    permission_revision: i64,
    turn_cost_revision: i64,
}

fn expected_from_parts(parts: ExpectedParts<'_>) -> GoConversionExpectedView {
    GoConversionExpectedView {
        polling_machine_id: parts.polling_machine_id,
        legacy_scopes: parts.legacy_scopes.to_vec(),
        lifecycle_updated_at: parts.lifecycle_updated_at.map(str::to_owned),
        source_profile_id: parts.source.map(|source| source.profile_id),
        source_binding_revision: parts.source.map(|source| source.binding_revision),
        source_account_revision: parts.source.map(|source| source.account_revision),
        snapshot_attempt: parts.snapshot.map(|snapshot| snapshot.attempt),
        snapshot_hub_started_at: parts
            .snapshot
            .map(|snapshot| wire_time(snapshot.hub_started_at)),
        launches: parts.launches.to_vec(),
        permission_revision: parts.permission_revision,
        turn_cost_revision: parts.turn_cost_revision,
    }
}

fn preview_material(
    owner_id: Uuid,
    confirmation_id: Uuid,
    kind: GoConversionKind,
    account: &str,
    expected: &GoConversionExpectedView,
    affected: &GoConversionAffectedView,
    blockers: &[Blocker],
) -> serde_json::Value {
    serde_json::json!({
        "owner_id": owner_id,
        "confirmation_id": confirmation_id,
        "kind": kind,
        "account": account,
        "expected": expected,
        "affected": {
            "chats": affected.chats.iter().map(|c| serde_json::json!({
                "id": c.conversation_id, "machine_id": c.machine_id, "harness": c.harness,
                "model": c.model, "title": c.title
            })).collect::<Vec<_>>(),
            "rules": affected.rules.iter().map(|r| serde_json::json!({
                "machine_id": r.machine_id, "harness": r.harness,
                "group_kind": r.group_kind, "provider_group": r.provider_group,
                "target_kind": r.target_kind, "target_subscription": r.target_subscription,
                "target_account": r.target_account, "revision": r.revision
            })).collect::<Vec<_>>(),
            "schedules": affected.schedules.iter().map(|s| serde_json::json!({
                "id": s.schedule_id, "enabled": s.enabled, "revision": s.revision
            })).collect::<Vec<_>>(),
        },
        "blockers": blockers.iter().map(|b| b.code).collect::<Vec<_>>(),
    })
}

pub(crate) async fn affected_rules_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    effective_scopes: &[LegacyFreeScope],
) -> Result<Vec<GoConversionAffectedRuleView>, sqlx::Error> {
    let rules_raw: Vec<RuleRow> = sqlx::query_as(
        "select machine_id, harness, group_kind, provider_group, target_kind,
                    target_subscription, target_account, revision
               from quota_binding_overrides where owner_id=$1
              order by machine_id, harness, group_kind, provider_group",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    let scope_pairs: BTreeSet<(Uuid, String)> = effective_scopes
        .iter()
        .map(|scope| (scope.machine_id, scope.harness.clone()))
        .collect();
    Ok(rules_raw
        .into_iter()
        .filter(
            |(
                machine,
                harness,
                group_kind,
                group,
                target_kind,
                subscription,
                target_account,
                _,
            )| {
                let target_hit = target_kind == "pair"
                    && subscription.as_deref() == Some(GO_SUBSCRIPTION)
                    && target_account.as_deref() == Some(account);
                let scope_hit = scope_pairs.contains(&(*machine, harness.clone()))
                    && ((group_kind == "prefix" && group == "opencode-go")
                        || (group_kind == "native" && harness == "opencode"));
                target_hit || scope_hit
            },
        )
        .map(
            |(
                machine_id,
                harness,
                group_kind,
                provider_group,
                target_kind,
                target_subscription,
                target_account,
                revision,
            )| {
                GoConversionAffectedRuleView {
                    machine_id,
                    harness,
                    group_kind,
                    provider_group,
                    target_kind,
                    target_subscription,
                    target_account,
                    revision,
                }
            },
        )
        .collect())
}

fn preview_hash(material: &serde_json::Value) -> String {
    let encoded = serde_json::to_vec(material).expect("preview material serialises");
    let mut hasher = Sha256::new();
    hasher.update(b"canterlot:go-conversion-preview:v1:");
    hasher.update(encoded);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join("")
}

async fn registration_revision(
    conn: &mut PgConnection,
    native: NativeCatalog<'_>,
    owner_id: Uuid,
    account: &str,
    sources: &[GoDeclaredSourceView],
) -> Result<Option<Vec<u8>>, sqlx::Error> {
    let (Some((registry, restore)), [source]) = (native, sources) else {
        return Ok(None);
    };
    owner::registration_revision_in_tx(
        conn,
        registry,
        owner_id,
        source.machine_id,
        restore,
        account,
    )
    .await
}

async fn build_preview_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    body: &GoConversionPreviewBody,
    confirmation_id: Option<Uuid>,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
    native: NativeCatalog<'_>,
) -> Result<PreviewBuild, GoSourcesError> {
    if owner_id.is_nil() || !valid_account(&body.account) || body.polling_machine_id.is_nil() {
        return Err(GoSourcesError::Invalid("conversion_target"));
    }
    let names = machine_names_in_tx(&mut *conn, owner_id).await?;
    if !names.contains_key(&body.polling_machine_id) {
        return Err(GoSourcesError::Invalid("polling_machine"));
    }
    let confirmation_id = confirmation_id.unwrap_or_else(Uuid::now_v7);
    let mut blockers = Vec::new();
    let declared_scopes =
        quota_lifecycle::legacy_go_scopes_in_tx(&mut *conn, owner_id, &body.account).await?;
    let required_legacy_scopes = scope_views(&declared_scopes, &names);
    let effective_scopes = match body.kind {
        GoConversionKind::Fresh | GoConversionKind::Recovery => {
            if !body.legacy_scopes.is_empty() {
                return Err(GoSourcesError::Invalid("legacy_scopes"));
            }
            Vec::new()
        }
        GoConversionKind::Conversion => {
            let requested = parse_scopes(&body.legacy_scopes)?;
            let requested = if requested.is_empty() {
                declared_scopes.clone()
            } else {
                requested
            };
            let mut declared = declared_scopes.clone();
            declared.sort_by(|left, right| {
                left.machine_id
                    .as_bytes()
                    .cmp(right.machine_id.as_bytes())
                    .then_with(|| left.harness.as_bytes().cmp(right.harness.as_bytes()))
            });
            declared.dedup();
            if requested != declared {
                blockers.push(Blocker::new(
                    "legacy_scopes_mismatch",
                    "Подтвердите ровно все старые области этого входа Go",
                ));
            }
            if requested.is_empty() {
                blockers.push(Blocker::new(
                    "legacy_scopes_missing",
                    "У аккаунта нет старых областей для перевода",
                ));
            }
            requested
        }
    };
    let legacy_scopes = scope_views(&effective_scopes, &names);
    for scope in &effective_scopes {
        if !names.contains_key(&scope.machine_id) {
            return Err(GoSourcesError::Invalid("legacy_scope_machine"));
        }
    }
    let source_rows: Vec<(Uuid, Uuid, Uuid, String, i64)> = sqlx::query_as(
        "select s.machine_id, s.profile_id, s.binding_revision, s.source_state, s.account_revision
           from go_profile_sources s join machines m on m.id=s.machine_id
          where m.owner_id=$1 and s.account=$2 order by s.machine_id",
    )
    .bind(owner_id)
    .bind(&body.account)
    .fetch_all(&mut *conn)
    .await?;
    let sources: Vec<GoDeclaredSourceView> = source_rows
        .iter()
        .map(
            |(machine_id, profile_id, binding_revision, state, account_revision)| {
                GoDeclaredSourceView {
                    machine_id: *machine_id,
                    machine_name: names.get(machine_id).cloned().unwrap_or_default(),
                    profile_id: *profile_id,
                    binding_revision: *binding_revision,
                    source_state: state.clone(),
                    account_revision: *account_revision,
                }
            },
        )
        .collect();
    let mut expected_source: Option<GoDeclaredSourceView> = None;
    if sources.is_empty() {
        blockers.push(Blocker::new(
            "source_missing",
            "Нет объявления источника именованного профиля",
        ));
    } else if sources.len() > 1 {
        blockers.push(Blocker::new(
            "source_conflict",
            "Аккаунт объявлен на нескольких машинах; выберите один источник",
        ));
    } else {
        let source = sources[0].clone();
        if source.machine_id != body.polling_machine_id {
            blockers.push(Blocker::scoped(
                "polling_machine_mismatch",
                "Машина опросчика не совпадает с машиной объявления источника",
                source.machine_id,
                None,
            ));
        } else if source.source_state != "ready" {
            blockers.push(Blocker::scoped(
                "source_not_ready",
                format!("Источник в состоянии {}", source.source_state),
                source.machine_id,
                None,
            ));
        } else {
            expected_source = Some(source);
        }
    }
    let launch_rows: Vec<(String, i64, String)> = sqlx::query_as(
        "select l.harness, l.catalog_generation, l.catalog_state
           from go_launch_declarations l join machines m on m.id=l.machine_id
          where m.owner_id=$1 and l.account=$2 and l.machine_id=$3
          order by l.harness collate \"C\"",
    )
    .bind(owner_id)
    .bind(&body.account)
    .bind(body.polling_machine_id)
    .fetch_all(&mut *conn)
    .await?;
    let launches: Vec<GoCatalogExpectationView> = launch_rows
        .iter()
        .map(|(harness, generation, _)| GoCatalogExpectationView {
            harness: harness.clone(),
            generation: *generation,
        })
        .collect();
    // Источник только для опроса не объявляет управляемых запусков v1.
    // Перевод старых подписок по-прежнему требует их прежнего каталога.
    let native_revision = if expected_source.is_some()
        && (body.kind == GoConversionKind::Recovery
            || (launches.is_empty() && body.kind == GoConversionKind::Fresh))
    {
        registration_revision(conn, native, owner_id, &body.account, &sources).await?
    } else {
        None
    };
    if (launches.is_empty() || body.kind == GoConversionKind::Recovery) && native_revision.is_none()
    {
        blockers.push(Blocker::new(
            "catalog_missing",
            "На машине опросчика нет объявленного каталога запуска этой пары",
        ));
    }
    for (harness, _, state) in &launch_rows {
        if state != "ready" {
            blockers.push(Blocker::scoped(
                if state == "stale" {
                    "catalog_stale"
                } else {
                    "catalog_missing"
                },
                format!("Каталог запуска {} в состоянии {}", harness, state),
                body.polling_machine_id,
                Some(harness.clone()),
            ));
        }
    }
    let lifecycle_row: Option<(String, DateTime<Utc>)> = sqlx::query_as(
        "select mode, updated_at from quota_pair_lifecycle
          where owner_id=$1 and provider='opencode' and account=$2",
    )
    .bind(owner_id)
    .bind(&body.account)
    .fetch_optional(&mut *conn)
    .await?;
    let lifecycle_updated_at = match lifecycle_row {
        Some((mode, updated_at)) if mode == "named" => {
            blockers.push(Blocker::new(
                "already_named",
                "Пара уже переведена в именованный режим",
            ));
            Some(wire_time(updated_at))
        }
        Some((mode, updated_at)) if mode == "legacy" => {
            if body.kind == GoConversionKind::Fresh {
                blockers.push(Blocker::new(
                    "lifecycle_conflict",
                    "У пары уже есть прежняя запись режима; нужен явный перевод",
                ));
            }
            Some(wire_time(updated_at))
        }
        Some((_, updated_at)) => Some(wire_time(updated_at)),
        None => None,
    };
    match body.kind {
        GoConversionKind::Fresh | GoConversionKind::Recovery => {
            if body.account == canterlot_proto::limits::OWNER_ACCOUNT {
                blockers.push(Blocker::new(
                    "owner_account_conversion_required",
                    "Метку owner можно только явно перевести из старого входа",
                ));
            }
            if !declared_scopes.is_empty() {
                blockers.push(Blocker::new(
                    "legacy_source_conflict",
                    "Метка уже занята прежним входом Go; нужен явный перевод или другая метка",
                ));
            }
        }
        GoConversionKind::Conversion => {
            if declared_scopes.is_empty() {
                blockers.push(Blocker::new(
                    "legacy_source_missing",
                    "Нет прежнего входа Go для перевода",
                ));
            }
        }
    }
    let state = go_usage::load_poll_state_in_tx(&mut *conn, owner_id, &body.account).await?;
    let snapshot =
        go_usage::load_latest_snapshot_in_tx(&mut *conn, owner_id, &body.account).await?;
    let max_age = limits
        .stale_after
        .min(std::time::Duration::from_secs(5 * 60));
    let strict = quota_lifecycle::current_go_snapshot_in_tx(
        &mut *conn,
        owner_id,
        &body.account,
        now,
        max_age,
    )
    .await?;
    match &strict {
        Ok(current) => {
            if current.snapshot.machine_id != body.polling_machine_id {
                blockers.push(Blocker::new(
                    "polling_machine_mismatch",
                    "Первый успешный прямой опрос снят другой машиной",
                ));
            }
            if let Some(source) = expected_source.as_ref() {
                let state_source = current.state.source;
                if state_source.is_none_or(|source_state| {
                    source_state.machine_id != source.machine_id
                        || source_state.profile_id != source.profile_id
                        || source_state.binding_revision != source.binding_revision
                }) {
                    blockers.push(Blocker::new(
                        "source_mismatch",
                        "Текущий источник опроса не совпадает с объявлением",
                    ));
                }
            }
        }
        Err(quota_lifecycle::SnapshotReject::Missing)
        | Err(quota_lifecycle::SnapshotReject::SourceMissing) => blockers.push(Blocker::new(
            "snapshot_missing",
            "Нужен первый успешный прямой опрос пары",
        )),
        Err(reason) => blockers.push(Blocker::new(
            "snapshot_stale",
            format!(
                "Последний прямой снимок не допускается: {}",
                reason.as_str()
            ),
        )),
    }
    if state
        .as_ref()
        .is_some_and(|state| state.outstanding.is_some())
    {
        blockers.push(Blocker::new(
            "poll_in_flight",
            "Дождитесь завершения текущей попытки опроса",
        ));
    }
    let permission = go_policy::load_account_permissions_in_tx(&mut *conn, owner_id, &body.account)
        .await
        .map_err(|_| GoSourcesError::Invalid("account_permissions"))?;
    let turn_cost = go_policy::load_turn_cost_in_tx(&mut *conn, owner_id).await?;
    let expected = expected_from_parts(ExpectedParts {
        polling_machine_id: body.polling_machine_id,
        legacy_scopes: &legacy_scopes,
        lifecycle_updated_at: lifecycle_updated_at.as_deref(),
        source: expected_source.as_ref(),
        snapshot: snapshot.as_ref(),
        launches: &launches,
        permission_revision: permission.revision,
        turn_cost_revision: turn_cost.revision,
    });
    let mut affected_blockers = Vec::new();
    let affected = match body.kind {
        GoConversionKind::Fresh | GoConversionKind::Recovery => GoConversionAffectedView {
            chats: Vec::new(),
            rules: Vec::new(),
            schedules: Vec::new(),
        },
        GoConversionKind::Conversion => {
            let pair = QuotaPair::new(GO_SUBSCRIPTION, &body.account)
                .map_err(|_| GoSourcesError::Invalid("account"))?;
            let chats_raw = quota_lifecycle::legacy_go_affected_chats_in_tx(
                &mut *conn,
                owner_id,
                &pair,
                &effective_scopes,
            )
            .await?;
            let chat_ids: Vec<Uuid> = chats_raw.iter().map(|chat| chat.0).collect();
            let schedules = quota_lifecycle::legacy_go_affected_schedules_in_tx(
                &mut *conn,
                owner_id,
                &pair,
                &effective_scopes,
                &chat_ids,
            )
            .await?;
            let rules =
                affected_rules_in_tx(&mut *conn, owner_id, &body.account, &effective_scopes)
                    .await?;
            let chats = chats_raw
                .into_iter()
                .map(|(conversation_id, title, machine_id, harness, model)| {
                    GoConversionAffectedChatView {
                        conversation_id,
                        title,
                        machine_id,
                        machine_name: names.get(&machine_id).cloned(),
                        harness,
                        model,
                    }
                })
                .collect();
            if !chat_ids.is_empty() || !schedules.is_empty() || !rules.is_empty() {
                let schedule_views: Vec<GoConversionAffectedScheduleView> = schedules
                    .iter()
                    .map(|schedule| GoConversionAffectedScheduleView {
                        schedule_id: schedule.id,
                        name: schedule.name.clone(),
                        enabled: schedule.enabled,
                        revision: schedule.revision,
                    })
                    .collect();
                match quota_lifecycle::legacy_go_idle_blocker_in_tx(
                    &mut *conn,
                    owner_id,
                    &chat_ids,
                    &schedules,
                    state
                        .as_ref()
                        .is_some_and(|state| state.outstanding.is_some()),
                )
                .await?
                {
                    None => {}
                    Some(code) => affected_blockers.push(Blocker::new(
                        code,
                        "Есть незавершённая работа старого входа; дождитесь её завершения",
                    )),
                }
                GoConversionAffectedView {
                    chats,
                    rules,
                    schedules: schedule_views,
                }
            } else {
                GoConversionAffectedView {
                    chats,
                    rules,
                    schedules: Vec::new(),
                }
            }
        }
    };
    blockers.extend(affected_blockers);
    let mut recovery_material = None;
    let mut recovery_sample = None;
    if body.kind == GoConversionKind::Recovery
        && blockers.is_empty()
        && let Ok(current) = strict
    {
        match recovery::evidence(conn, &current.snapshot, native, confirmation_id).await? {
            Ok(material) => {
                recovery_material = Some(material);
                recovery_sample = Some(current.snapshot);
            }
            Err(blocker) => blockers.push(blocker),
        }
    }
    let conflict = blockers.iter().any(|blocker| {
        matches!(
            blocker.code,
            "source_conflict"
                | "polling_machine_mismatch"
                | "source_mismatch"
                | "source_not_ready"
                | "already_named"
                | "legacy_source_conflict"
                | "legacy_scopes_mismatch"
                | "lifecycle_conflict"
                | "owner_account_conversion_required"
        )
    });
    let missing = blockers.iter().any(|blocker| {
        matches!(
            blocker.code,
            "source_missing" | "catalog_missing" | "snapshot_missing" | "legacy_source_missing"
        )
    });
    let status = if conflict {
        GoAccountStatus::Conflicted
    } else if missing {
        GoAccountStatus::Missing
    } else if !blockers.is_empty() {
        GoAccountStatus::Stale
    } else {
        GoAccountStatus::Ready
    };
    let mut material = preview_material(
        owner_id,
        confirmation_id,
        body.kind,
        &body.account,
        &expected,
        &affected,
        &blockers,
    );
    if let Some(revision) = native_revision {
        material["native_revision"] = serde_json::json!(revision);
    }
    if let Some(recovery) = recovery_material {
        material["recovery"] = recovery;
    }
    let preview_id = preview_hash(&material);
    let view = GoConversionPreviewView {
        preview_id,
        confirmation_id,
        kind: body.kind,
        account: body.account.clone(),
        status,
        blockers: blockers.iter().map(Blocker::view).collect(),
        polling_machine_id: body.polling_machine_id,
        polling_machine_name: names.get(&body.polling_machine_id).cloned(),
        legacy_scopes: legacy_scopes.clone(),
        required_legacy_scopes,
        expected,
        affected,
        notice: if body.kind == GoConversionKind::Recovery {
            "Старые замеры подтверждают источник опроса. Только владелец может подтвердить, что это та же подписка. История и запреты сохранятся. Права будут сброшены, запуск потребует отдельной привязки и новых замеров.".to_owned()
        } else {
            NOTICE.to_owned()
        },
    };
    Ok(PreviewBuild {
        view,
        blockers,
        recovery_sample,
    })
}

pub async fn preview_conversion(
    pool: &PgPool,
    owner_id: Uuid,
    body: &GoConversionPreviewBody,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
) -> Result<GoConversionPreviewView, GoSourcesError> {
    preview_for_owner(pool, owner_id, body, now, limits, None).await
}

/// Тонкая обёртка для чтения через существующую транзакцию настроек: без
/// собственной транзакции и без записи. Возвращаемая `view` содержит приватные
/// идентификаторы подтверждения и предпросмотра; безопасная проекция их не выводит.
pub(crate) async fn preview_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    body: &GoConversionPreviewBody,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
    native: NativeCatalog<'_>,
) -> Result<GoConversionPreviewView, GoSourcesError> {
    let build = build_preview_in_tx(conn, owner_id, body, None, now, limits, native).await?;
    Ok(build.view)
}

pub(crate) async fn fresh_preview_with_confirmation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    body: &GoConversionPreviewBody,
    confirmation_id: Option<Uuid>,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
    native: NativeCatalog<'_>,
) -> Result<GoConversionPreviewView, GoSourcesError> {
    if body.kind != GoConversionKind::Fresh || !body.legacy_scopes.is_empty() {
        return Err(GoSourcesError::Invalid("fresh_preview"));
    }
    let build =
        build_preview_in_tx(conn, owner_id, body, confirmation_id, now, limits, native).await?;
    Ok(build.view)
}

pub(crate) async fn conversion_preview_with_confirmation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    body: &GoConversionPreviewBody,
    confirmation_id: Option<Uuid>,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
    native: NativeCatalog<'_>,
) -> Result<GoConversionPreviewView, GoSourcesError> {
    if body.kind != GoConversionKind::Conversion || !body.legacy_scopes.is_empty() {
        return Err(GoSourcesError::Invalid("conversion_preview"));
    }
    let build =
        build_preview_in_tx(conn, owner_id, body, confirmation_id, now, limits, native).await?;
    Ok(build.view)
}

pub(crate) async fn preview_for_owner(
    pool: &PgPool,
    owner_id: Uuid,
    body: &GoConversionPreviewBody,
    now: DateTime<Utc>,
    limits: &LimitsConfig,
    native: NativeCatalog<'_>,
) -> Result<GoConversionPreviewView, GoSourcesError> {
    let mut tx =
        crate::db::begin_with(pool, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
    let build = build_preview_in_tx(&mut tx, owner_id, body, None, now, limits, native).await?;
    tx.commit().await?;
    Ok(build.view)
}

fn expectation_from_view(
    view: &GoConversionExpectedView,
) -> Result<PairConfirmationExpectation, GoSourcesError> {
    Ok(PairConfirmationExpectation {
        source_profile_id: view.source_profile_id,
        source_binding_revision: view.source_binding_revision,
        source_account_revision: view.source_account_revision,
        snapshot_attempt: view.snapshot_attempt,
        snapshot_hub_started_at: view
            .snapshot_hub_started_at
            .as_deref()
            .map(parse_wire_time)
            .transpose()?,
        lifecycle_updated_at: view
            .lifecycle_updated_at
            .as_deref()
            .map(parse_wire_time)
            .transpose()?,
        launches: Some(
            view.launches
                .iter()
                .map(|launch| quota_lifecycle::CatalogExpectation {
                    harness: launch.harness.clone(),
                    generation: launch.generation,
                })
                .collect(),
        ),
        permission_revision: Some(view.permission_revision),
        turn_cost_revision: Some(view.turn_cost_revision),
    })
}

pub async fn confirm_conversion_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    body: &GoConversionConfirmBody,
    _now: DateTime<Utc>,
    limits: &LimitsConfig,
) -> Result<GoAccountsView, GoSourcesError> {
    register_in_tx(conn, owner_id, body, limits, None).await?;
    inventory_in_tx(conn, None, owner_id, Utc::now(), limits).await
}

pub(crate) async fn register_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    body: &GoConversionConfirmBody,
    limits: &LimitsConfig,
    native: NativeCatalog<'_>,
) -> Result<(), GoSourcesError> {
    if owner_id.is_nil()
        || !valid_account(&body.account)
        || body.confirmation_id.is_nil()
        || body.preview_id.is_empty()
        || body.preview_id.len() > 128
    {
        return Err(GoSourcesError::Invalid("conversion_confirmation"));
    }
    if body.same_subscription != (body.kind == GoConversionKind::Recovery) {
        return Err(GoSourcesError::Invalid("same_subscription"));
    }
    crate::conversations::lock_owner(&mut *conn, owner_id).await?;
    if body.kind == GoConversionKind::Recovery {
        recovery::lock_before_pair(conn, owner_id, body.expected.polling_machine_id).await?;
    }
    go_usage::lock_poll_pair_in_tx(&mut *conn, owner_id, &body.account).await?;
    let now = Utc::now();
    let preview_body = GoConversionPreviewBody {
        kind: body.kind,
        account: body.account.clone(),
        polling_machine_id: body.expected.polling_machine_id,
        legacy_scopes: if body.kind == GoConversionKind::Conversion {
            body.expected.legacy_scopes.clone()
        } else {
            Vec::new()
        },
    };
    let built = build_preview_in_tx(
        &mut *conn,
        owner_id,
        &preview_body,
        Some(body.confirmation_id),
        now,
        limits,
        native,
    )
    .await?;
    if built.view.preview_id != body.preview_id || built.view.expected != body.expected {
        return Err(GoSourcesError::Stale("preview_changed"));
    }
    if let Some(blocker) = built.blockers.first() {
        return Err(GoSourcesError::Conflict(blocker.code));
    }
    let expected = expectation_from_view(&body.expected)?;
    let pair = QuotaPair::new(GO_SUBSCRIPTION, &body.account)
        .map_err(|_| GoSourcesError::Invalid("account"))?;
    let scopes = if body.kind == GoConversionKind::Conversion {
        parse_scopes(&body.expected.legacy_scopes)?
    } else {
        Vec::new()
    };
    match body.kind {
        GoConversionKind::Conversion => {
            let confirmation = ConversionConfirmation {
                confirmation_id: body.confirmation_id,
                polling_machine_id: body.expected.polling_machine_id,
                legacy_scopes: scopes,
                expected: Some(expected),
            };
            quota_lifecycle::confirm_legacy_pair_conversion_with_limits_in_tx(
                &mut *conn,
                owner_id,
                &pair,
                &confirmation,
                now,
                limits,
            )
            .await?;
        }
        GoConversionKind::Recovery => {
            let sample = built
                .recovery_sample
                .ok_or(GoSourcesError::Stale("recovery_evidence"))?;
            quota_lifecycle::recover_unused_pair_in_tx(
                conn,
                &sample,
                &expected,
                body.confirmation_id,
                now,
                limits,
            )
            .await?;
        }
        GoConversionKind::Fresh => {
            let confirmation = FreshPairConfirmation {
                confirmation_id: body.confirmation_id,
                polling_machine_id: body.expected.polling_machine_id,
                expected: Some(expected),
            };
            quota_lifecycle::confirm_fresh_named_pair_with_limits_in_tx(
                &mut *conn,
                owner_id,
                &pair,
                &confirmation,
                now,
                limits,
            )
            .await?;
        }
    }
    Ok(())
}

#[allow(dead_code, reason = "Читатели проекции появятся в следующем срезе")]
pub(crate) mod subscription_readings;
pub use subscription_readings::{GoRemainingWindow, GoSubscriptionHarness, GoSubscriptionReading};

#[cfg(test)]
mod subscription_readings_tests;
