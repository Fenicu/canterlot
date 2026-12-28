//! Выбор и транзакционное назначение именованной пары OpenCode Go: предпросмотр
//! без записи, модель прав и проверка привязки до фактической выдачи.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use canterlot_proto::limits::valid_account;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, Postgres, Transaction};
use uuid::Uuid;

use crate::config::LimitsConfig;
use crate::conversations::{Created, NewConversation};
use crate::delivery::submit::{SubmitInput, SubmittedInput};
use crate::go_named::{AuthorizedGoChoice, GoPricing, NamedError, NamedValidationContext};
use crate::go_policy::{
    self, ApprovalConsumption, ExplicitApproval, ExplicitApprovalUse, GoPolicyError,
    NamedPolicyOrigin, NamedTurnContext,
};
use crate::quota_identity::QuotaPair;
use crate::quota_lifecycle::{self, GO_SUBSCRIPTION, SelectorFactsRequest};
use crate::quota_turns::{
    self, TurnAssignment, TurnAssignmentError, TurnBilling, TurnRegistration,
    TurnRegistrationOutcome,
};
use crate::session::Registry;
use crate::session_tools::go_selection::{
    self, AccountEligibility, AccountIdentity, AccountInput, AccountIntent, AccountPermissions,
    AccountStatus, Actor, BillingEvidence, CandidateIdentity, EffectiveThresholds, HardAccessBlock,
    PaidWindows, ParallelCapacity, Refusal, ScoreFacts, SelectionBasis, SelectionInput,
    SelectionOutcome, TurnCost, Workload,
};
use crate::session_tools::routing::{
    self, Considered, Decision, HarnessCatalog, NamedAccountOption, NamedCandidateSelection,
    NamedRouteSelections, NamedSelectedChoice, Policy, ProviderThresholds, RouteError,
    RouteRequest,
};

#[derive(Debug, thiserror::Error)]
pub enum GoAccountError {
    #[error("invalid account request: {0}")]
    Invalid(&'static str),
    #[error("policy error: {0}")]
    Policy(#[from] GoPolicyError),
    #[error("named chat error: {0}")]
    Named(#[from] NamedError),
    #[error("route error")]
    Route(RouteError),
    #[error("legacy path selected")]
    LegacySelected,
    #[error("database error")]
    Db(#[from] sqlx::Error),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccountTrace {
    pub account: String,
    pub harness: String,
    pub model: String,
    pub profile_id: Option<Uuid>,
    pub binding_revision: Option<Uuid>,
    pub effective_price: Option<String>,
    pub outcome: String,
    pub basis: Option<String>,
    pub refusal: Option<Refusal>,
    pub reason: String,
    pub score: Option<ScoreFacts>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateTrace {
    pub harness: String,
    pub model: String,
    pub resolved_model: Option<String>,
    pub account_intent: String,
    pub verdict: String,
    pub reason: String,
    pub selected_account: Option<String>,
    pub selected_price: Option<String>,
    pub effective_price: Option<String>,
    pub accounts: Vec<AccountTrace>,
}

#[derive(Clone, Debug)]
pub struct ApprovalRequiredChoice {
    pub choice: AuthorizedGoChoice,
    pub intent: AccountIntent,
    pub basis: SelectionBasis,
    pub decision: Decision,
    pub candidate_index: usize,
}

#[derive(Clone, Debug)]
pub struct GoRoutePreview {
    pub policy_revision: i64,
    pub turn_cost: u8,
    pub decision: Result<Decision, RouteError>,
    pub candidates: Vec<CandidateTrace>,
    pub selected_choice: Option<AuthorizedGoChoice>,
    pub selected_intent: Option<AccountIntent>,
    pub selected_basis: Option<SelectionBasis>,
    pub approval_required: Option<ApprovalRequiredChoice>,
    /// Индекс выбранного кандидата политики; у прежнего пути пусто.
    pub(crate) selected_candidate_index: Option<usize>,
}

impl GoRoutePreview {
    pub fn chosen_account(&self) -> Option<&str> {
        self.selected_choice
            .as_ref()
            .map(|choice| choice.account.as_str())
    }

    pub fn chosen_price(&self) -> Option<GoPricing> {
        self.selected_choice.as_ref().map(|choice| choice.pricing)
    }

    pub fn candidate(&self, harness: &str, model: &str) -> Option<&CandidateTrace> {
        self.candidates
            .iter()
            .find(|trace| trace.harness == harness && trace.model == model)
    }
}

#[derive(Clone, Debug)]
pub struct InitialGoInput {
    pub idempotency_key: String,
    pub content: Vec<crate::delivery::submit::ContentBlock>,
    pub received_at: DateTime<Utc>,
    pub origin: Option<Value>,
}

#[derive(Clone, Debug)]
pub struct GoRouteQuery {
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub request: RouteRequest,
    pub intents: Vec<AccountIntent>,
    pub actor: Actor,
    pub now: DateTime<Utc>,
    pub stale: Duration,
    pub force_busy: Vec<(String, String)>,
    pub schedule_rules: Option<routing::ScheduleRules>,
}

/// Запрос прямого выбора модели Go без сохранённого типа задачи маршрута.
#[derive(Clone, Debug)]
pub struct GoDirectQuery {
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub harness: String,
    pub model: String,
    pub effort: Option<String>,
    pub intent: AccountIntent,
    pub actor: Actor,
    pub now: DateTime<Utc>,
    pub stale: Duration,
    pub request: RouteRequest,
}

/// Сохранённый кандидат маршрутной политики, закреплённый вместе с парой Go.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PinnedRoute {
    pub task_type: String,
    pub level: Option<String>,
    pub candidate: routing::Candidate,
}

impl PinnedRoute {
    /// Точная закреплённая пара всё ещё должна быть кандидатом типа задачи;
    /// запасной кандидат с той же моделью не подставляется.
    pub async fn verify_in_tx(
        &self,
        conn: &mut PgConnection,
        owner_id: Uuid,
    ) -> Result<(), GoAccountError> {
        let (policy, _) = routing::load_policy(&mut *conn, owner_id).await?;
        let task = policy
            .task_types
            .get(&self.task_type)
            .ok_or(GoAccountError::Named(NamedError::DeclarationChanged(
                "policy_candidate",
            )))?;
        if !task
            .candidates
            .iter()
            .any(|candidate| candidate == &self.candidate)
        {
            return Err(GoAccountError::Named(NamedError::DeclarationChanged(
                "policy_candidate",
            )));
        }
        Ok(())
    }
}

pub struct PlacePinnedGoChatRequest<'a> {
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub choice: AuthorizedGoChoice,
    pub intent: AccountIntent,
    pub basis: SelectionBasis,
    pub effort: String,
    pub actor: Actor,
    pub origin: NamedPolicyOrigin,
    pub approval: Option<ExplicitApprovalUse>,
    pub template: NewConversation,
    pub initial: InitialGoInput,
    pub limits: LimitsConfig,
    pub registry: &'a Registry,
    pub correlation_id: Uuid,
    pub context: &'a NamedValidationContext,
    pub turn_cost: u8,
    pub candidates: Vec<CandidateTrace>,
}

pub struct PlaceGoChatRequest<'a> {
    pub query: GoRouteQuery,
    pub origin: NamedPolicyOrigin,
    pub approval: Option<ExplicitApprovalUse>,
    pub template: NewConversation,
    pub initial: InitialGoInput,
    pub limits: LimitsConfig,
    pub registry: &'a Registry,
    pub correlation_id: Uuid,
    pub context: &'a NamedValidationContext,
}

/// Владельческое создание именованного чата: прямой выбор модели или
/// маршрут политики. Выбор заново пересчитывается под замками владельца,
/// машины и пар, чат создаётся без выдуманного первого сообщения.
pub enum OwnerGoSelection<'a> {
    Route(&'a GoRouteQuery),
    Direct(&'a GoDirectQuery),
}

pub struct PlaceOwnerGoChatRequest<'a> {
    pub selection: OwnerGoSelection<'a>,
    pub template: NewConversation,
    pub limits: LimitsConfig,
    pub registry: &'a Registry,
    pub correlation_id: Uuid,
    pub context: &'a NamedValidationContext,
}

pub enum PlacedOwnerGoChat {
    Named {
        created: Created,
        decision: Decision,
    },
    Legacy {
        decision: Decision,
    },
}

pub struct SubmitGoInputRequest<'a> {
    pub input: SubmitInput,
    pub choice: &'a AuthorizedGoChoice,
    pub actor: Actor,
    pub origin: NamedPolicyOrigin,
    pub intent: AccountIntent,
    pub approval: Option<ExplicitApprovalUse>,
    /// Явное усилие целевой модели для #459; без него сохраняется действующее.
    pub target_effort: Option<String>,
    pub context: &'a NamedValidationContext,
}

pub struct PlacedGoChat {
    pub created: Created,
    pub submitted: SubmittedInput,
    pub choice: AuthorizedGoChoice,
    pub intent: AccountIntent,
    pub basis: SelectionBasis,
    pub assignment: TurnAssignment,
    pub approval_id: Option<Uuid>,
    pub turn_cost: u8,
    pub candidates: Vec<CandidateTrace>,
}

impl std::fmt::Debug for PlacedGoChat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlacedGoChat")
            .field("conversation_id", &self.created.conversation_id)
            .field("submitted", &self.submitted)
            .field("choice", &self.choice)
            .field("assignment", &self.assignment)
            .field("approval_id", &self.approval_id)
            .finish()
    }
}

#[derive(sqlx::FromRow)]
struct LaunchRow {
    machine_id: Uuid,
    harness: String,
    account: String,
    profile_id: Uuid,
    binding_revision: Uuid,
    catalog_generation: i64,
    catalog_state: String,
    connection_id: Uuid,
    restore_generation: Uuid,
    source_profile_id: Option<Uuid>,
    source_binding_revision: Option<Uuid>,
    source_state: Option<String>,
    source_connection_id: Option<Uuid>,
    source_restore_generation: Option<Uuid>,
    source_account_revision: Option<i64>,
    current_account_revision: Option<i64>,
    current_catalog_generation: Option<i64>,
    installation_restore: Option<Uuid>,
    model_details: Value,
}

struct NamedSelectionBuild {
    selections: NamedRouteSelections,
    turn_cost: u8,
    observed_at: DateTime<Utc>,
}

struct NamedSelectionContext<'a> {
    owner_id: Uuid,
    machine_id: Uuid,
    policy: &'a Policy,
    request: &'a RouteRequest,
    intents: &'a [AccountIntent],
    actor: Actor,
    approval: Option<&'a ExplicitApprovalUse>,
    stale: Duration,
    context: &'a NamedValidationContext,
    bypass_soft_threshold: bool,
}

struct NamedRouteResult {
    policy: Policy,
    revision: i64,
    turn_cost: u8,
    route: Result<(Decision, Option<NamedSelectedChoice>), RouteError>,
    selections: NamedRouteSelections,
    approval_required: Option<ApprovalRequiredChoice>,
}

pub(crate) fn effective_thresholds(policy: &Policy) -> EffectiveThresholds {
    let thresholds: Option<&ProviderThresholds> = policy.providers.get(GO_SUBSCRIPTION);
    EffectiveThresholds {
        five_hour: thresholds
            .and_then(|entry| entry.max_five_hour_percent)
            .unwrap_or(100.0),
        weekly: thresholds
            .and_then(|entry| entry.max_weekly_percent)
            .unwrap_or(100.0),
        monthly: thresholds
            .and_then(|entry| entry.max_monthly_percent)
            .unwrap_or(100.0),
    }
}

fn billing_for(price: GoPricing) -> BillingEvidence {
    match price {
        GoPricing::Free => BillingEvidence::Free,
        GoPricing::Paid => BillingEvidence::Paid,
    }
}

fn approval_matches_choice(approval: &ExplicitApproval, choice: &AuthorizedGoChoice) -> bool {
    approval.owner_id == choice.owner_id
        && approval.machine_id == choice.machine_id
        && approval.harness == choice.harness
        && approval.account == choice.account
        && approval.profile_id == choice.profile_id
        && approval.binding_revision == choice.binding_revision
        && approval.account_revision == choice.account_revision
        && approval.catalog_generation == choice.catalog_generation
        && approval.model == choice.model
        && approval.pricing == choice.pricing.as_str()
}

async fn list_accounts_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "select account from (
           select s.account from go_profile_sources s
             join machines m on m.id=s.machine_id and m.owner_id=$1
            where s.machine_id=$2
           union
           select l.account from go_launch_declarations l
             join machines m on m.id=l.machine_id and m.owner_id=$1
            where l.machine_id=$2
           union
           select q.account from quota_pair_lifecycle q
            where q.owner_id=$1 and q.provider='opencode' and q.mode='named'
              and q.polling_machine_id=$2
           union
           select p.account from go_usage_poll_state p
            where p.owner_id=$1 and p.provider='opencode' and p.source_machine_id=$2
         ) accounts
         order by account collate \"C\"",
    )
    .bind(owner_id)
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await
}

async fn lock_accounts_sorted_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
) -> Result<Vec<String>, sqlx::Error> {
    let mut locked: BTreeSet<String> = BTreeSet::new();
    loop {
        let accounts = list_accounts_in_tx(&mut *conn, owner_id, machine_id).await?;
        let pending: Vec<String> = accounts
            .into_iter()
            .filter(|account| !locked.contains(account))
            .collect();
        if pending.is_empty() {
            break;
        }
        let mut all: BTreeSet<String> = locked.clone();
        all.extend(pending);
        for account in &all {
            if valid_account(account) {
                crate::go_usage::lock_poll_pair_in_tx(&mut *conn, owner_id, account).await?;
            }
        }
        locked.extend(all);
    }
    Ok(locked.into_iter().collect())
}

/// Взять строки машины и всех учётных записей в стабильном порядке до целевой
/// очереди. Владелец уже заблокирован вызывающим; дополнительные имена,
/// например закреплённая пара очереди, входят в тот же отсортированный набор.
pub(crate) async fn prelock_machine_accounts_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    extra_accounts: &[String],
) -> Result<(), sqlx::Error> {
    if owner_id.is_nil() || machine_id.is_nil() {
        return Err(sqlx::Error::InvalidArgument(
            "invalid named prelock subject".into(),
        ));
    }
    let machine: Option<Uuid> =
        sqlx::query_scalar("select id from machines where id=$1 and owner_id=$2 for no key update")
            .bind(machine_id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    if machine.is_none() {
        return Err(sqlx::Error::RowNotFound);
    }
    let mut locked: BTreeSet<String> = BTreeSet::new();
    loop {
        let mut all: BTreeSet<String> = locked.clone();
        all.extend(list_accounts_in_tx(&mut *conn, owner_id, machine_id).await?);
        for account in extra_accounts {
            if valid_account(account) {
                all.insert(account.clone());
            }
        }
        let pending: Vec<String> = all
            .into_iter()
            .filter(|account| !locked.contains(account))
            .collect();
        if pending.is_empty() {
            break;
        }
        for account in &pending {
            crate::go_usage::lock_poll_pair_in_tx(&mut *conn, owner_id, account).await?;
        }
        locked.extend(pending);
    }
    Ok(())
}

async fn load_launch_rows_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
) -> Result<Vec<LaunchRow>, sqlx::Error> {
    sqlx::query_as(
        "select l.machine_id, l.harness, l.account, l.profile_id, l.binding_revision,
                l.catalog_generation, l.catalog_state, l.connection_id,
                l.restore_generation,
                s.profile_id as source_profile_id,
                s.binding_revision as source_binding_revision,
                s.source_state,
                s.connection_id as source_connection_id,
                s.restore_generation as source_restore_generation,
                s.account_revision as source_account_revision,
                ar.revision as current_account_revision,
                cg.generation as current_catalog_generation,
                (select restore_generation from installation) as installation_restore,
                coalesce(
                  (
                    select jsonb_agg(
                             jsonb_build_object(
                               'model', gm.model,
                               'efforts', gm.efforts,
                               'default_effort', gm.default_effort
                             ) order by gm.model
                           )
                      from go_launch_models gm
                     where gm.machine_id=l.machine_id and gm.harness=l.harness
                       and gm.account=l.account
                  ),
                  '[]'::jsonb
                ) as model_details
           from go_launch_declarations l
           join machines m on m.id=l.machine_id and m.owner_id=$1
           left join go_profile_sources s
             on s.machine_id=l.machine_id and s.account=l.account
           left join go_account_revisions ar
             on ar.machine_id=s.machine_id and ar.account=s.account
           left join go_catalog_generations cg
             on cg.machine_id=l.machine_id and cg.harness=l.harness
            and cg.account=l.account
          where l.machine_id=$2
          order by l.account collate \"C\", l.harness",
    )
    .bind(owner_id)
    .bind(machine_id)
    .fetch_all(&mut *conn)
    .await
}

fn launch_model_details(row: &LaunchRow) -> Vec<crate::go_declarations::GoLaunchModel> {
    serde_json::from_value(row.model_details.clone()).unwrap_or_default()
}

fn launch_unavailable_reason(
    row: &LaunchRow,
    context: &NamedValidationContext,
    model: &str,
) -> Option<(HardAccessBlock, &'static str)> {
    let _ = row.machine_id;
    if row.connection_id != context.connection_id
        || row.restore_generation != context.restore_generation
        || row.source_connection_id != Some(context.connection_id)
        || row.source_restore_generation != Some(context.restore_generation)
        || row.installation_restore != Some(context.restore_generation)
    {
        return Some((
            HardAccessBlock::BindingConflict,
            "connection_or_restore_changed",
        ));
    }
    if row.source_profile_id != Some(row.profile_id)
        || row.source_binding_revision != Some(row.binding_revision)
        || row.source_state.as_deref() != Some("ready")
    {
        return Some((HardAccessBlock::ProfileUnavailable, "source_not_ready"));
    }
    if row.source_account_revision.is_none()
        || row.source_account_revision != row.current_account_revision
        || row.current_catalog_generation != Some(row.catalog_generation)
    {
        return Some((HardAccessBlock::BindingConflict, "revision_changed"));
    }
    let details = launch_model_details(row);
    let Some(detail) = details.iter().find(|detail| detail.model == model) else {
        return Some((HardAccessBlock::ProfileUnavailable, "model_not_declared"));
    };
    if row.catalog_state != "ready"
        || details.is_empty()
        || detail.efforts.is_empty()
        || !detail
            .efforts
            .iter()
            .any(|effort| effort == &detail.default_effort)
    {
        return Some((HardAccessBlock::ProfileUnavailable, "model_not_declared"));
    }
    None
}

pub(crate) fn hard_access_from_failure(code: &str) -> Option<HardAccessBlock> {
    match code {
        "wire_invalid_key" | "wire_unauthorized" | "wire_account_invalid" => {
            Some(HardAccessBlock::AuthUnavailable)
        }
        "wire_access_not_confirmed" => Some(HardAccessBlock::AccessDenied),
        "wire_source_missing"
        | "wire_source_changed"
        | "wire_source_linked"
        | "wire_source_overpermissive"
        | "wire_state_invalid"
        | "wire_profile_not_found"
        | "wire_revision_stale" => Some(HardAccessBlock::ProfileUnavailable),
        _ => None,
    }
}

pub(crate) fn hard_access_block_from_state(
    state: Option<&crate::go_usage::PollState>,
) -> Option<HardAccessBlock> {
    let state = state?;
    let code = state.hard_failure_code.as_deref().or_else(|| {
        state
            .last_failure
            .as_ref()
            .map(|failure| failure.code.as_str())
    })?;
    hard_access_from_failure(code)
}

pub(crate) fn hard_access_reason(block: HardAccessBlock) -> &'static str {
    match block {
        HardAccessBlock::AuthUnavailable => "auth_unavailable",
        HardAccessBlock::AccessDenied => "access_denied",
        HardAccessBlock::BindingConflict => "binding_conflict",
        HardAccessBlock::ProfileUnavailable => "profile_unavailable",
    }
}

pub(crate) async fn load_choice_admission_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<(EffectiveThresholds, TurnCost), sqlx::Error> {
    let (policy, _) = routing::load_policy(&mut *conn, owner_id).await?;
    let thresholds = effective_thresholds(&policy);
    let cost = go_policy::load_turn_cost_in_tx(&mut *conn, owner_id)
        .await
        .map_err(|error| match error {
            GoPolicyError::Db(error) => error,
            _ => sqlx::Error::Protocol("invalid go turn cost".into()),
        })?;
    let turn_cost = TurnCost::new(i16::from(cost.turn_cost))
        .map_err(|_| sqlx::Error::Protocol("invalid go turn cost".into()))?;
    Ok((thresholds, turn_cost))
}

pub(crate) async fn active_parallel_turns_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    harness: &str,
    model: &str,
    account: &str,
    exclude: Option<Uuid>,
) -> Result<u64, sqlx::Error> {
    let count: i64 = sqlx::query_scalar(
        "select count(*) from quota_turn_assignments a
           join conversations c on c.id=a.conversation_id and c.owner_id=a.owner_id
           left join go_command_bindings b on b.command_id=a.turn_id
          where a.owner_id=$1 and a.subscription='opencode' and a.account=$2
            and a.harness=$3
            and a.state in ('assigned','active','uncertain')
            and coalesce(b.model, c.model)=$4 and a.conversation_id is distinct from $5
            and (b.command_id is null or (b.harness=$3 and b.account=$2))",
    )
    .bind(owner_id)
    .bind(account)
    .bind(harness)
    .bind(model)
    .bind(exclude)
    .fetch_one(&mut *conn)
    .await?;
    Ok(u64::try_from(count).unwrap_or(0))
}

pub(crate) type ScheduleWindow = Option<(f64, DateTime<Utc>, Option<DateTime<Utc>>)>;

pub(crate) fn schedule_window_reading(
    window: &crate::go_usage::WindowSnapshot,
    observed_at: DateTime<Utc>,
) -> (f64, DateTime<Utc>, Option<DateTime<Utc>>) {
    let used = if window.status == crate::go_usage::WindowStatus::Ok {
        f64::from(window.percent)
    } else {
        100.0
    };
    (used, observed_at, Some(window.resets_at))
}

/// Общие факты окон расписания для предвыбора и окончательного допуска:
/// доверенный источник пары, актуальный успех без более позднего отказа,
/// время хаба как момент наблюдения, отдельное отображение каждого
/// rate_limited окна и его собственный срок сброса.
pub(crate) fn schedule_window_facts(
    choice: &AuthorizedGoChoice,
    context: &NamedValidationContext,
    state: Option<&crate::go_usage::PollState>,
    snapshot: Option<&crate::go_usage::PublishedSnapshot>,
    now: DateTime<Utc>,
) -> (ScheduleWindow, ScheduleWindow) {
    let Some(state) = state else {
        return (None, None);
    };
    let Some(source) = state.source.as_ref() else {
        return (None, None);
    };
    if source.machine_id != choice.machine_id
        || source.profile_id != choice.profile_id
        || source.binding_revision != choice.binding_revision
    {
        return (None, None);
    }
    let Some(snapshot) = snapshot else {
        return (None, None);
    };
    if snapshot.owner_id != choice.owner_id
        || snapshot.pair.subscription != GO_SUBSCRIPTION
        || snapshot.pair.account != choice.account
        || snapshot.machine_id != choice.machine_id
        || snapshot.profile_id != choice.profile_id
        || snapshot.binding_revision != choice.binding_revision
        || snapshot.connection_id != context.connection_id
        || snapshot.restore_generation != context.restore_generation
        || state.last_success_attempt != Some(snapshot.attempt)
        || state
            .last_failure
            .as_ref()
            .is_some_and(|failure| failure.attempt >= snapshot.attempt)
        || snapshot.hub_started_at > now
    {
        return (None, None);
    }
    let observed_at = snapshot.hub_started_at;
    (
        Some(schedule_window_reading(&snapshot.rolling, observed_at)),
        Some(schedule_window_reading(&snapshot.weekly, observed_at)),
    )
}

pub(crate) async fn schedule_window_facts_in_tx(
    conn: &mut PgConnection,
    choice: &AuthorizedGoChoice,
    context: &NamedValidationContext,
    now: DateTime<Utc>,
) -> Result<(ScheduleWindow, ScheduleWindow), sqlx::Error> {
    let state =
        crate::go_usage::load_poll_state_in_tx(&mut *conn, choice.owner_id, &choice.account)
            .await?;
    let snapshot =
        crate::go_usage::load_latest_snapshot_in_tx(&mut *conn, choice.owner_id, &choice.account)
            .await?;
    Ok(schedule_window_facts(
        choice,
        context,
        state.as_ref(),
        snapshot.as_ref(),
        now,
    ))
}

async fn build_named_selections_in_tx(
    conn: &mut PgConnection,
    ctx: &NamedSelectionContext<'_>,
) -> Result<NamedSelectionBuild, GoAccountError> {
    let NamedSelectionContext {
        owner_id,
        machine_id,
        policy,
        request,
        intents,
        actor,
        approval: approval_use,
        stale,
        context,
        bypass_soft_threshold,
    } = ctx;
    let owner_id = *owner_id;
    let machine_id = *machine_id;
    let actor = *actor;
    let stale = (*stale).min(context.stale_after);
    let cost_view = go_policy::load_turn_cost_in_tx(&mut *conn, owner_id).await?;
    let turn_cost = TurnCost::new(i16::from(cost_view.turn_cost))
        .map_err(|_| GoAccountError::Invalid("turn_cost"))?;
    let accounts = lock_accounts_sorted_in_tx(&mut *conn, owner_id, machine_id).await?;
    let observed_at: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    let launch_rows = load_launch_rows_in_tx(&mut *conn, owner_id, machine_id).await?;
    let approval = match approval_use {
        Some(use_) => {
            match go_policy::load_explicit_approval_in_tx(&mut *conn, owner_id, use_.approval_id)
                .await?
            {
                Some(approval)
                    if approval.requested_by_conversation_id == use_.requester_conversation_id
                        && approval.operation_key == use_.operation_key =>
                {
                    Some(approval)
                }
                _ => None,
            }
        }
        None => None,
    };
    let mut permissions: BTreeMap<String, go_policy::AccountPermissionView> = BTreeMap::new();
    for account in &accounts {
        permissions.insert(
            account.clone(),
            go_policy::load_account_permissions_in_tx(&mut *conn, owner_id, account).await?,
        );
    }
    let thresholds = effective_thresholds(policy);
    let Some(task) = policy.task_types.get(&request.task_type) else {
        return Ok(NamedSelectionBuild {
            selections: NamedRouteSelections::default(),
            turn_cost: turn_cost.get(),
            observed_at,
        });
    };
    let permission_for = |account: &str| -> go_policy::AccountPermissionView {
        permissions
            .get(account)
            .copied()
            .unwrap_or(go_policy::AccountPermissionView {
                auto_enabled: false,
                delegates_allowed: false,
                revision: 0,
            })
    };
    let mut selections: Vec<Option<NamedCandidateSelection>> =
        Vec::with_capacity(task.candidates.len());
    for (index, candidate) in task.candidates.iter().enumerate() {
        let intent = intents.get(index).cloned().unwrap_or(AccountIntent::Absent);
        if matches!(intent, AccountIntent::Absent) {
            selections.push(None);
            continue;
        }
        let resolved_model = Some(candidate.model.clone());
        let model = candidate.model.clone();
        let price = context
            .authority
            .resolve_price(&mut *conn, owner_id, &model)
            .await
            .map_err(|error| match error {
                NamedError::Db(error) => GoAccountError::Db(error),
                other => GoAccountError::Named(other),
            })?;
        let parallel_limit = policy
            .max_parallel
            .get(&format!("{}/{}", candidate.harness, model))
            .map(|limit| (*limit).max(0) as u64);
        let billing = billing_for(price);
        let mut options = Vec::with_capacity(accounts.len());
        for account in &accounts {
            let perms = permission_for(account);
            let make_unavailable = |hard: HardAccessBlock| {
                unavailable_account_input(UnavailableAccount {
                    harness: &candidate.harness,
                    model: &model,
                    account,
                    perms: &perms,
                    thresholds,
                    billing,
                    parallel_limit,
                    hard,
                })
            };
            let row = launch_rows
                .iter()
                .find(|row| row.harness == candidate.harness && row.account == *account);
            let unavailable = match row {
                Some(row) => launch_unavailable_reason(row, context, &model)
                    .map(|(hard, detail)| (hard, detail.to_owned())),
                None => Some((
                    HardAccessBlock::ProfileUnavailable,
                    "launch_declaration_missing".to_owned(),
                )),
            };
            if let Some((hard, detail)) = unavailable {
                let input = AccountInput {
                    identity: AccountIdentity {
                        harness: candidate.harness.clone(),
                        model: model.clone(),
                        account: account.clone(),
                    },
                    permissions: AccountPermissions {
                        auto_eligible: perms.auto_enabled,
                        delegates_allowed: perms.delegates_allowed,
                        explicit_approval_granted: false,
                    },
                    eligibility: AccountEligibility::Unavailable,
                    hard_access: Some(hard),
                    thresholds,
                    status: AccountStatus::Unknown,
                    windows: PaidWindows {
                        five_hour: None,
                        weekly: None,
                        monthly: None,
                    },
                    billing,
                    free_blocked: false,
                    reserve_active: false,
                    parallel: ParallelCapacity {
                        active: 0,
                        limit: parallel_limit,
                    },
                    workload: Workload::default(),
                    historical_paid: 0,
                };
                options.push(NamedAccountOption {
                    input,
                    choice: None,
                    price,
                    profile_id: row.map(|row| row.profile_id),
                    binding_revision: row.map(|row| row.binding_revision),
                    efforts: Vec::new(),
                    default_effort: String::new(),
                    unavailable_reason: Some(detail),
                    schedule_five: None,
                    schedule_weekly: None,
                });
                continue;
            }
            let row = row.expect("ready launch row");
            let detail = launch_model_details(row)
                .into_iter()
                .find(|detail| detail.model == model)
                .expect("declared model detail");
            let choice = AuthorizedGoChoice::new(
                owner_id,
                machine_id,
                candidate.harness.clone(),
                account.clone(),
                row.profile_id,
                row.binding_revision,
                row.source_account_revision.expect("ready account revision"),
                row.catalog_generation,
                model.clone(),
                price,
            );
            let pair = match crate::go_named::load_designated_pair_in_tx(&mut *conn, &choice).await
            {
                Ok(pair) => pair,
                Err(NamedError::Db(error)) => return Err(GoAccountError::Db(error)),
                Err(NamedError::PairNotNamed) => {
                    let input = make_unavailable(HardAccessBlock::BindingConflict);
                    options.push(NamedAccountOption {
                        input,
                        choice: None,
                        price,
                        profile_id: Some(row.profile_id),
                        binding_revision: Some(row.binding_revision),
                        efforts: Vec::new(),
                        default_effort: String::new(),
                        unavailable_reason: Some("pair_not_named".to_owned()),
                        schedule_five: None,
                        schedule_weekly: None,
                    });
                    continue;
                }
                Err(NamedError::PairConflict(reason)) => {
                    let input = make_unavailable(HardAccessBlock::BindingConflict);
                    options.push(NamedAccountOption {
                        input,
                        choice: None,
                        price,
                        profile_id: Some(row.profile_id),
                        binding_revision: Some(row.binding_revision),
                        efforts: Vec::new(),
                        default_effort: String::new(),
                        unavailable_reason: Some(format!("pair_conflict:{reason}")),
                        schedule_five: None,
                        schedule_weekly: None,
                    });
                    continue;
                }
                Err(_) => {
                    let input = make_unavailable(HardAccessBlock::ProfileUnavailable);
                    options.push(NamedAccountOption {
                        input,
                        choice: None,
                        price,
                        profile_id: Some(row.profile_id),
                        binding_revision: Some(row.binding_revision),
                        efforts: Vec::new(),
                        default_effort: String::new(),
                        unavailable_reason: Some("pair_unavailable".to_owned()),
                        schedule_five: None,
                        schedule_weekly: None,
                    });
                    continue;
                }
            };
            let facts = match quota_lifecycle::load_named_selector_facts_in_tx(
                &mut *conn,
                &SelectorFactsRequest {
                    owner_id,
                    machine_id,
                    harness: &candidate.harness,
                    account,
                    pair: &pair,
                    billing,
                    thresholds,
                    expected_minutes: task.expected_minutes,
                    stale_after: stale,
                    turn_cost,
                    now: observed_at,
                },
                matches!(intent, AccountIntent::Auto),
            )
            .await
            {
                Ok(facts) => facts,
                Err(quota_lifecycle::QuotaLifecycleError::Db(error)) => {
                    return Err(GoAccountError::Db(error));
                }
                Err(_) => {
                    let input = make_unavailable(HardAccessBlock::ProfileUnavailable);
                    options.push(NamedAccountOption {
                        input,
                        choice: None,
                        price,
                        profile_id: Some(row.profile_id),
                        binding_revision: Some(row.binding_revision),
                        efforts: Vec::new(),
                        default_effort: String::new(),
                        unavailable_reason: Some("selector_facts_unavailable".to_owned()),
                        schedule_five: None,
                        schedule_weekly: None,
                    });
                    continue;
                }
            };
            let state =
                crate::go_usage::load_poll_state_in_tx(&mut *conn, owner_id, account).await?;
            let hard_access = hard_access_block_from_state(state.as_ref());
            let explicit_approval_granted = approval.as_ref().is_some_and(|approval| {
                approval.owner_id == owner_id
                    && approval.state == "granted"
                    && approval_matches_choice(approval, &choice)
                    && approval_use.is_some_and(|use_| {
                        use_.requester_conversation_id == approval.requested_by_conversation_id
                            && use_.operation_key == approval.operation_key
                    })
            });
            let workload = facts.workload;
            let parallel_active = active_parallel_turns_in_tx(
                &mut *conn,
                owner_id,
                &candidate.harness,
                &model,
                account,
                None,
            )
            .await?;
            let (schedule_five, schedule_weekly) = schedule_window_facts(
                &choice,
                context,
                state.as_ref(),
                facts.last_success_snapshot.as_ref(),
                observed_at,
            );
            let input = AccountInput {
                identity: AccountIdentity {
                    harness: candidate.harness.clone(),
                    model: model.clone(),
                    account: account.clone(),
                },
                permissions: AccountPermissions {
                    auto_eligible: perms.auto_enabled,
                    delegates_allowed: perms.delegates_allowed,
                    explicit_approval_granted,
                },
                eligibility: facts.eligibility,
                hard_access,
                thresholds,
                status: facts.status,
                windows: facts.windows,
                billing,
                free_blocked: facts.free_block.blocked || facts.free_block.ambiguous_legacy,
                reserve_active: facts.reserve_active,
                parallel: ParallelCapacity {
                    active: parallel_active,
                    limit: parallel_limit,
                },
                workload: Workload {
                    active_paid: workload.active_paid,
                    awaiting_reflection_paid: workload.awaiting_reflection_paid,
                    free: workload.free,
                },
                historical_paid: facts.historical_paid,
            };
            options.push(NamedAccountOption {
                input,
                choice: Some(choice),
                price,
                profile_id: Some(row.profile_id),
                binding_revision: Some(row.binding_revision),
                efforts: detail.efforts,
                default_effort: detail.default_effort,
                unavailable_reason: None,
                schedule_five,
                schedule_weekly,
            });
        }
        let inputs: Vec<AccountInput> = options.iter().map(|option| option.input.clone()).collect();
        let selection_input = SelectionInput {
            candidate: CandidateIdentity {
                harness: candidate.harness.clone(),
                model: model.clone(),
            },
            intent: intent.clone(),
            actor,
            turn_cost,
            general_block: None,
            bypass_soft_threshold: *bypass_soft_threshold,
            accounts: &inputs,
        };
        let decision = go_selection::select(&selection_input);
        selections.push(Some(NamedCandidateSelection {
            intent,
            resolved_model,
            model_price: Some(price),
            actor,
            turn_cost,
            decision,
            options,
        }));
    }
    Ok(NamedSelectionBuild {
        selections: NamedRouteSelections {
            candidates: selections,
        },
        turn_cost: turn_cost.get(),
        observed_at,
    })
}

struct UnavailableAccount<'a> {
    harness: &'a str,
    model: &'a str,
    account: &'a str,
    perms: &'a go_policy::AccountPermissionView,
    thresholds: EffectiveThresholds,
    billing: BillingEvidence,
    parallel_limit: Option<u64>,
    hard: HardAccessBlock,
}

fn unavailable_account_input(spec: UnavailableAccount<'_>) -> AccountInput {
    let UnavailableAccount {
        harness,
        model,
        account,
        perms,
        thresholds,
        billing,
        parallel_limit,
        hard,
    } = spec;
    AccountInput {
        identity: AccountIdentity {
            harness: harness.to_owned(),
            model: model.to_owned(),
            account: account.to_owned(),
        },
        permissions: AccountPermissions {
            auto_eligible: perms.auto_enabled,
            delegates_allowed: perms.delegates_allowed,
            explicit_approval_granted: false,
        },
        eligibility: AccountEligibility::Unavailable,
        hard_access: Some(hard),
        thresholds,
        status: AccountStatus::Unknown,
        windows: PaidWindows {
            five_hour: None,
            weekly: None,
            monthly: None,
        },
        billing,
        free_blocked: false,
        reserve_active: false,
        parallel: ParallelCapacity {
            active: 0,
            limit: parallel_limit,
        },
        workload: Workload::default(),
        historical_paid: 0,
    }
}

#[derive(Clone, Copy)]
enum RouteShape<'a> {
    Policy,
    Direct {
        harness: &'a str,
        model: &'a str,
        effort: Option<&'a str>,
    },
    Pinned {
        choice: &'a AuthorizedGoChoice,
        effort: &'a str,
    },
}

fn direct_candidate(harness: &str, model: &str, effort: Option<&str>) -> routing::Candidate {
    routing::Candidate {
        harness: harness.to_owned(),
        model: model.to_owned(),
        effort: effort.map(str::to_owned),
        levels: None,
        preset: None,
        nudge: None,
        exclude_workdirs: Vec::new(),
        watchdog_minutes: None,
        go_intent: None,
    }
}

fn synthetic_policy(base: Policy, task_key: &str, candidate: routing::Candidate) -> Policy {
    let task = routing::TaskType {
        title: task_key.to_owned(),
        candidates: vec![candidate],
        preset: None,
        isolated: None,
        expected_minutes: routing::DEFAULT_EXPECTED_MINUTES,
    };
    let mut policy = base;
    policy.task_types = BTreeMap::from([(task_key.to_owned(), task)]);
    policy
}

fn verify_and_filter_pinned(
    mut build: NamedSelectionBuild,
    expected: &AuthorizedGoChoice,
    owner_id: Uuid,
    machine_id: Uuid,
    bypass_soft_threshold: bool,
) -> Result<NamedSelectionBuild, GoAccountError> {
    let original = build
        .selections
        .candidates
        .first()
        .cloned()
        .flatten()
        .ok_or(GoAccountError::Named(NamedError::DeclarationMissing))?;
    let option = original
        .options
        .iter()
        .find(|option| {
            option.input.identity.harness == expected.harness
                && option.input.identity.model == expected.model
                && option.input.identity.account == expected.account
        })
        .cloned()
        .ok_or(GoAccountError::Named(NamedError::DeclarationMissing))?;
    let Some(fresh) = option.choice.as_ref() else {
        let reason = option.unavailable_reason.as_deref().unwrap_or_default();
        return Err(GoAccountError::Named(match reason {
            "launch_declaration_missing" | "pair_unavailable" => NamedError::DeclarationMissing,
            "model_not_declared" => NamedError::ModelNotDeclared,
            value if value.starts_with("pair_conflict:") => {
                NamedError::PairConflict("pair_conflict")
            }
            "pair_not_named" => NamedError::PairNotNamed,
            _ => NamedError::DeclarationChanged("pinned_choice"),
        }));
    };
    if fresh.owner_id != owner_id
        || fresh.machine_id != machine_id
        || fresh.harness != expected.harness
        || fresh.account != expected.account
        || fresh.model != expected.model
    {
        return Err(GoAccountError::Named(NamedError::DeclarationChanged(
            "pinned_choice",
        )));
    }
    if fresh.pricing != expected.pricing {
        return Err(GoAccountError::Named(NamedError::PricingMismatch));
    }
    if fresh.profile_id != expected.profile_id
        || fresh.binding_revision != expected.binding_revision
        || fresh.account_revision != expected.account_revision
        || fresh.catalog_generation != expected.catalog_generation
    {
        return Err(GoAccountError::Named(NamedError::DeclarationChanged(
            "pinned_choice",
        )));
    }
    if fresh != expected {
        return Err(GoAccountError::Named(NamedError::DeclarationChanged(
            "pinned_choice",
        )));
    }
    let inputs = vec![option.input.clone()];
    let selection_input = SelectionInput {
        candidate: CandidateIdentity {
            harness: expected.harness.clone(),
            model: expected.model.clone(),
        },
        intent: original.intent.clone(),
        actor: original.actor,
        turn_cost: original.turn_cost,
        general_block: None,
        bypass_soft_threshold,
        accounts: &inputs,
    };
    let decision = go_selection::select(&selection_input);
    build.selections.candidates[0] = Some(NamedCandidateSelection {
        intent: original.intent,
        resolved_model: original.resolved_model,
        model_price: original.model_price,
        actor: original.actor,
        turn_cost: original.turn_cost,
        decision,
        options: vec![option],
    });
    Ok(build)
}

fn approval_required_choice(
    policy: &Policy,
    request: &RouteRequest,
    selections: &NamedRouteSelections,
    route: &Result<(Decision, Option<NamedSelectedChoice>), RouteError>,
    revision: i64,
    actor: Actor,
    bypass_soft_threshold: bool,
) -> Option<ApprovalRequiredChoice> {
    if !matches!(
        actor,
        Actor::Delegate {
            can_request_approval: true
        }
    ) {
        return None;
    }
    let Err(RouteError::NoExecutor { considered, .. }) = route else {
        return None;
    };
    let task = policy.task_types.get(&request.task_type)?;
    for (index, candidate) in task.candidates.iter().enumerate() {
        let Some(selection) = selections
            .candidates
            .get(index)
            .and_then(|entry| entry.as_ref())
        else {
            continue;
        };
        let AccountIntent::Explicit(target) = &selection.intent else {
            continue;
        };
        let Some(option) = selection.options.iter().find(|option| {
            option.input.identity.account == *target
                && option.input.identity.harness == candidate.harness
                && option.input.identity.model == candidate.model
        }) else {
            continue;
        };
        let refused = selection.decision.accounts.iter().any(|entry| {
            entry.identity == option.input.identity
                && matches!(
                    entry.result,
                    go_selection::AccountResult::Refused(Refusal::ApprovalRequired)
                )
        });
        if !refused {
            continue;
        }
        let reached = considered.iter().any(|entry| {
            entry.harness == candidate.harness
                && entry.model == candidate.model
                && matches!(
                    entry.verdict.as_str(),
                    "policy_refused" | "account_refused" | "limits_over" | "quota_paused"
                )
        });
        if !reached {
            continue;
        }
        let Some(choice) = option.choice.clone() else {
            continue;
        };
        let mut input = option.input.clone();
        input.permissions.explicit_approval_granted = true;
        let inputs = vec![input];
        let decision = go_selection::select(&SelectionInput {
            candidate: CandidateIdentity {
                harness: candidate.harness.clone(),
                model: candidate.model.clone(),
            },
            intent: selection.intent.clone(),
            actor,
            turn_cost: selection.turn_cost,
            general_block: None,
            bypass_soft_threshold,
            accounts: &inputs,
        });
        let SelectionOutcome::Selected(selected) = &decision.outcome else {
            continue;
        };
        if selected.identity.account != *target {
            continue;
        }
        let Ok(effort) = routing::resolve_named_effort(
            &choice.model,
            &option.efforts,
            &option.default_effort,
            candidate.effort.as_deref(),
            request.level.as_deref(),
        ) else {
            continue;
        };
        let base = Decision {
            policy_revision: revision,
            task_type: request.task_type.clone(),
            level: request.level.clone(),
            harness: candidate.harness.clone(),
            model: choice.model.clone(),
            effort,
            preset: candidate.preset.clone().or_else(|| task.preset.clone()),
            nudge: candidate.nudge.clone().unwrap_or(Value::Bool(false)),
            watchdog_minutes: candidate.watchdog_minutes,
            expected_minutes: task.expected_minutes,
            go_account: Some(choice.account.clone()),
            go_pricing: Some(choice.pricing.as_str().to_owned()),
            go_basis: Some("explicit".to_owned()),
            go_intent: Some("explicit".to_owned()),
            considered: considered.clone(),
        };
        return Some(ApprovalRequiredChoice {
            choice,
            intent: selection.intent.clone(),
            basis: selected.basis.clone(),
            decision: base,
            candidate_index: index,
        });
    }
    None
}

async fn select_named_route_locked_inner(
    conn: &mut PgConnection,
    query: &GoRouteQuery,
    approval: Option<&ExplicitApprovalUse>,
    context: &NamedValidationContext,
    shape: RouteShape<'_>,
    bypass_soft_threshold: bool,
) -> Result<NamedRouteResult, GoAccountError> {
    if query.owner_id.is_nil() || query.machine_id.is_nil() {
        return Err(GoAccountError::Invalid("placement_subject"));
    }
    let _caller_now_ignored = query.now;
    crate::conversations::lock_owner(&mut *conn, query.owner_id).await?;
    let machine: Option<Uuid> =
        sqlx::query_scalar("select id from machines where id=$1 and owner_id=$2 for no key update")
            .bind(query.machine_id)
            .bind(query.owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    if machine.is_none() {
        return Err(GoAccountError::Invalid("machine_not_found"));
    }
    let (stored_policy, revision) = routing::load_policy(&mut *conn, query.owner_id).await?;
    let policy = match shape {
        RouteShape::Policy => stored_policy,
        RouteShape::Direct {
            harness,
            model,
            effort,
        } => synthetic_policy(
            stored_policy,
            &query.request.task_type,
            direct_candidate(harness, model, effort),
        ),
        RouteShape::Pinned { choice, effort } => synthetic_policy(
            stored_policy,
            &query.request.task_type,
            direct_candidate(&choice.harness, &choice.model, Some(effort)),
        ),
    };
    let selection_context = NamedSelectionContext {
        owner_id: query.owner_id,
        machine_id: query.machine_id,
        policy: &policy,
        request: &query.request,
        intents: &query.intents,
        actor: query.actor,
        approval,
        stale: query.stale,
        context,
        bypass_soft_threshold,
    };
    let build = build_named_selections_in_tx(&mut *conn, &selection_context).await?;
    let build = match shape {
        RouteShape::Pinned { choice, .. } => verify_and_filter_pinned(
            build,
            choice,
            query.owner_id,
            query.machine_id,
            bypass_soft_threshold,
        )?,
        _ => build,
    };
    let now = build.observed_at;
    let stale = query.stale.min(context.stale_after);
    let catalogs: std::collections::HashMap<String, HarnessCatalog> =
        routing::load_catalogs(&mut *conn, query.machine_id).await?;
    let mut whitelist = crate::session_tools::whitelist::view(&mut *conn, query.owner_id).await?;
    if let RouteShape::Direct { harness, model, .. } = shape {
        whitelist
            .entries
            .push(crate::session_tools::whitelist::WhitelistEntry {
                harness: harness.to_owned(),
                model: model.to_owned(),
            });
    }
    if let RouteShape::Pinned { choice, .. } = shape
        && query.request.task_type == "__direct"
    {
        whitelist
            .entries
            .push(crate::session_tools::whitelist::WhitelistEntry {
                harness: choice.harness.clone(),
                model: choice.model.clone(),
            });
    }
    let quota = routing::load_quota_read(&mut *conn, query.owner_id, now).await?;
    let live =
        routing::load_live_sessions(&mut *conn, query.owner_id, true, &quota.snapshot).await?;
    let exhausted = crate::free_tier::active_in_tx(&mut *conn, query.machine_id, now).await?;
    let route = routing::route_quota_with_named(
        routing::QuotaRouteInputs {
            policy: &policy,
            revision,
            whitelist: &whitelist.entries,
            catalogs: &catalogs,
            quota: &quota,
            live: &live,
            force_busy: &query.force_busy,
            owner_id: query.owner_id,
            machine_id: query.machine_id,
            stale,
            now,
            request: &query.request,
            bypass_limits: matches!(shape, RouteShape::Direct { .. } | RouteShape::Pinned { .. })
                && bypass_soft_threshold,
            exhausted: &exhausted,
            schedule_rules: query.schedule_rules,
        },
        &build.selections,
    );
    let approval_required = if matches!(shape, RouteShape::Pinned { .. }) {
        None
    } else {
        approval_required_choice(
            &policy,
            &query.request,
            &build.selections,
            &route,
            revision,
            query.actor,
            bypass_soft_threshold,
        )
    };
    Ok(NamedRouteResult {
        policy,
        revision,
        turn_cost: build.turn_cost,
        route,
        selections: build.selections,
        approval_required,
    })
}

async fn select_named_route_locked_in_tx(
    conn: &mut PgConnection,
    query: &GoRouteQuery,
    approval: Option<&ExplicitApprovalUse>,
    context: &NamedValidationContext,
) -> Result<NamedRouteResult, GoAccountError> {
    select_named_route_locked_inner(conn, query, approval, context, RouteShape::Policy, false).await
}

fn basis_label(basis: &SelectionBasis) -> &'static str {
    match basis {
        SelectionBasis::Explicit => "explicit",
        SelectionBasis::AutoPaid(_) => "auto_paid",
        SelectionBasis::AutoFree { .. } => "auto_free",
    }
}

fn build_traces(
    policy: &Policy,
    request: &RouteRequest,
    selections: &NamedRouteSelections,
    decision: &Result<(Decision, Option<NamedSelectedChoice>), RouteError>,
) -> Vec<CandidateTrace> {
    let Some(task) = policy.task_types.get(&request.task_type) else {
        return Vec::new();
    };
    let considered: Vec<Considered> = match decision {
        Ok((decision, _)) => decision.considered.clone(),
        Err(RouteError::NoExecutor { considered, .. }) => considered.clone(),
        Err(RouteError::UnknownTask { .. }) => Vec::new(),
    };
    let chosen_index = match decision {
        Ok((_, Some(choice))) => Some(choice.candidate_index),
        _ => None,
    };
    let mut traces = Vec::with_capacity(task.candidates.len());
    for (index, candidate) in task.candidates.iter().enumerate() {
        let selected_entry = selections
            .candidates
            .get(index)
            .and_then(|entry| entry.as_ref());
        let Some(selection) = selected_entry else {
            let (verdict, reason) = match decision {
                Ok((chosen, _))
                    if chosen_index == Some(index)
                        || (chosen_index.is_none()
                            && chosen.harness == candidate.harness
                            && chosen.model == candidate.model) =>
                {
                    ("chosen".to_owned(), String::new())
                }
                _ => ("not_evaluated".to_owned(), String::new()),
            };
            traces.push(CandidateTrace {
                harness: candidate.harness.clone(),
                model: candidate.model.clone(),
                resolved_model: None,
                account_intent: "absent".to_owned(),
                verdict,
                reason,
                selected_account: None,
                selected_price: None,
                effective_price: None,
                accounts: Vec::new(),
            });
            continue;
        };
        let resolved_model = selection.resolved_model.clone();
        let selected_account = match &selection.decision.outcome {
            SelectionOutcome::Selected(selected) => Some(selected.identity.account.clone()),
            _ => None,
        };
        let selected_price = selected_account.as_ref().and_then(|account| {
            selection
                .options
                .iter()
                .find(|option| option.input.identity.account == *account)
                .map(|option| option.price.as_str().to_owned())
        });
        let mut accounts = Vec::with_capacity(selection.options.len());
        for option in &selection.options {
            let identity = &option.input.identity;
            if let Some(account_decision) = selection.decision.accounts.iter().find(|entry| {
                entry.identity.harness == identity.harness
                    && entry.identity.model == identity.model
                    && entry.identity.account == identity.account
            }) {
                let (outcome, basis, refusal, score) = match &account_decision.result {
                    go_selection::AccountResult::Selected(basis) => (
                        "selected".to_owned(),
                        Some(basis_label(basis).to_owned()),
                        None,
                        account_decision.score.clone(),
                    ),
                    go_selection::AccountResult::Refused(refusal) => (
                        "refused".to_owned(),
                        None,
                        Some(refusal.clone()),
                        account_decision.score.clone(),
                    ),
                };
                accounts.push(AccountTrace {
                    account: option.input.identity.account.clone(),
                    harness: option.input.identity.harness.clone(),
                    model: option.input.identity.model.clone(),
                    profile_id: option.profile_id,
                    binding_revision: option.binding_revision,
                    effective_price: Some(option.price.as_str().to_owned()),
                    outcome,
                    basis,
                    refusal,
                    reason: account_decision.reason.clone(),
                    score,
                });
            } else {
                accounts.push(AccountTrace {
                    account: option.input.identity.account.clone(),
                    harness: option.input.identity.harness.clone(),
                    model: option.input.identity.model.clone(),
                    profile_id: option.profile_id,
                    binding_revision: option.binding_revision,
                    effective_price: Some(option.price.as_str().to_owned()),
                    outcome: "refused".to_owned(),
                    basis: None,
                    refusal: Some(Refusal::AccountUnavailable),
                    reason: option
                        .unavailable_reason
                        .clone()
                        .unwrap_or_else(|| "account unavailable".to_owned()),
                    score: None,
                });
            }
        }
        let matched_considered = considered.iter().find(|entry| {
            entry.harness == candidate.harness
                && (entry.model == candidate.model
                    || resolved_model.as_deref() == Some(entry.model.as_str()))
        });
        let index_chosen = chosen_index.is_none_or(|chosen| chosen == index);
        let (verdict, reason) = match decision {
            Ok((chosen, _))
                if index_chosen
                    && chosen.harness == candidate.harness
                    && resolved_model.as_deref().unwrap_or(&candidate.model)
                        == chosen.model.as_str()
                    && selected_account.is_some() =>
            {
                ("chosen".to_owned(), "account selected".to_owned())
            }
            Ok((chosen, _))
                if index_chosen
                    && chosen.harness == candidate.harness
                    && resolved_model.as_deref().unwrap_or(&candidate.model)
                        == chosen.model.as_str() =>
            {
                ("chosen".to_owned(), String::new())
            }
            _ => matched_considered
                .map(|entry| (entry.verdict.clone(), entry.reason.clone()))
                .unwrap_or_else(|| ("not_evaluated".to_owned(), String::new())),
        };
        traces.push(CandidateTrace {
            harness: candidate.harness.clone(),
            model: candidate.model.clone(),
            resolved_model,
            account_intent: match &selection.intent {
                AccountIntent::Absent => "absent".to_owned(),
                AccountIntent::Explicit(account) => format!("explicit:{account}"),
                AccountIntent::Auto => "auto".to_owned(),
            },
            verdict,
            reason,
            selected_account,
            selected_price,
            effective_price: selection.model_price.map(|price| price.as_str().to_owned()),
            accounts,
        });
    }
    traces
}

fn refusal_json(refusal: &Refusal) -> Value {
    json!({"code": refusal.code(), "detail": format!("{refusal:?}")})
}

/// Публичная трасса предпросмотра: выбранная пара, цена, K, запас каждого
/// аккаунта, отказы и статусы окон. Старые поля решения сохраняются рядом.
pub fn preview_json(preview: &GoRoutePreview) -> Value {
    let selected = preview.selected_choice.as_ref().map(|choice| {
        json!({
            "account": choice.account,
            "harness": choice.harness,
            "model": choice.model,
            "pricing": choice.pricing.as_str(),
            "profile_id": choice.profile_id,
            "binding_revision": choice.binding_revision,
            "account_revision": choice.account_revision,
            "catalog_generation": choice.catalog_generation,
            "basis": preview.selected_basis.as_ref().map(basis_label),
            "intent": preview.selected_intent.as_ref().map(|intent| match intent {
                AccountIntent::Absent => "absent",
                AccountIntent::Explicit(_) => "explicit",
                AccountIntent::Auto => "auto",
            }),
        })
    });
    let decision = match &preview.decision {
        Ok(decision) => serde_json::to_value(decision).unwrap_or(Value::Null),
        Err(_) => Value::Null,
    };
    let error = match &preview.decision {
        Ok(_) => Value::Null,
        Err(RouteError::UnknownTask { available }) => {
            json!({"kind": "unknown_task", "available": available})
        }
        Err(RouteError::NoExecutor { considered, reset }) => json!({
            "kind": "no_executor",
            "considered": considered,
            "reset": reset,
        }),
    };
    let candidates: Vec<Value> = preview
        .candidates
        .iter()
        .map(|trace| {
            let accounts: Vec<Value> = trace
                .accounts
                .iter()
                .map(|account| {
                    json!({
                        "account": account.account,
                        "harness": account.harness,
                        "model": account.model,
                        "profile_id": account.profile_id,
                        "binding_revision": account.binding_revision,
                        "effective_price": account.effective_price,
                        "outcome": account.outcome,
                        "basis": account.basis,
                        "refusal": account.refusal.as_ref().map(refusal_json),
                        "reason": account.reason,
                        "score": account.score.as_ref().map(|score| json!({
                            "M": score.margin,
                            "K": score.k,
                            "margin": score.margin,
                            "k": score.k,
                            "active_paid": score.active_paid,
                            "awaiting_reflection_paid": score.awaiting_reflection_paid,
                            "historical_paid": score.historical_paid,
                            "unobserved": score.unobserved,
                            "score": score.score,
                        })),
                    })
                })
                .collect();
            json!({
                "harness": trace.harness,
                "model": trace.model,
                "resolved_model": trace.resolved_model,
                "account_intent": trace.account_intent,
                "verdict": trace.verdict,
                "reason": trace.reason,
                "selected_account": trace.selected_account,
                "selected_price": trace.selected_price,
                "effective_price": trace.effective_price,
                "accounts": accounts,
            })
        })
        .collect();
    json!({
        "policy_revision": preview.policy_revision,
        "turn_cost": preview.turn_cost,
        "decision": decision,
        "error": error,
        "selected": selected,
        "approval_required": preview.approval_required.as_ref().map(|approval| json!({
            "account": approval.choice.account,
            "harness": approval.choice.harness,
            "model": approval.choice.model,
            "pricing": approval.choice.pricing.as_str(),
            "intent": "explicit",
            "decision": approval.decision,
        })),
        "candidates": candidates,
    })
}

fn preview_from_result(selected: NamedRouteResult, request: &RouteRequest) -> GoRoutePreview {
    let candidates = build_traces(
        &selected.policy,
        request,
        &selected.selections,
        &selected.route,
    );
    let (selected_choice, selected_intent, selected_basis, selected_candidate_index) =
        match &selected.route {
            Ok((_, Some(choice))) => (
                Some(choice.choice.clone()),
                Some(choice.intent.clone()),
                Some(choice.basis.clone()),
                Some(choice.candidate_index),
            ),
            Ok((_, None)) => (None, None, None, None),
            Err(_) => (None, None, None, None),
        };
    GoRoutePreview {
        policy_revision: selected.revision,
        turn_cost: selected.turn_cost,
        decision: selected.route.map(|(decision, _)| decision),
        candidates,
        selected_choice,
        selected_intent,
        selected_basis,
        approval_required: selected.approval_required,
        selected_candidate_index,
    }
}

pub async fn preview_go_route_in_tx(
    conn: &mut Transaction<'_, Postgres>,
    query: &GoRouteQuery,
    context: &NamedValidationContext,
) -> Result<GoRoutePreview, GoAccountError> {
    let mut savepoint = conn.begin().await?; // db::begin: savepoint
    let result = select_named_route_locked_in_tx(&mut savepoint, query, None, context).await;
    if let Err(error) = savepoint.rollback().await {
        return Err(GoAccountError::Db(error));
    }
    let selected = result?;
    Ok(preview_from_result(selected, &query.request))
}

pub async fn preview_go_route_with_bypass_in_tx(
    conn: &mut Transaction<'_, Postgres>,
    query: &GoRouteQuery,
    context: &NamedValidationContext,
    bypass_soft_threshold: bool,
) -> Result<GoRoutePreview, GoAccountError> {
    let mut savepoint = conn.begin().await?; // db::begin: savepoint
    let result = select_named_route_locked_inner(
        &mut savepoint,
        query,
        None,
        context,
        RouteShape::Policy,
        bypass_soft_threshold,
    )
    .await;
    if let Err(error) = savepoint.rollback().await {
        return Err(GoAccountError::Db(error));
    }
    let selected = result?;
    Ok(preview_from_result(selected, &query.request))
}

/// Прямой выбор конкретной модели Go без сохранённого типа задачи маршрута и
/// без старого каталога харнесса: пороги и параллельность берутся из политики
/// владельца, а профиль, модель и вход — из объявлений машины.
pub async fn preview_direct_go_route_in_tx(
    conn: &mut Transaction<'_, Postgres>,
    direct: &GoDirectQuery,
    context: &NamedValidationContext,
) -> Result<GoRoutePreview, GoAccountError> {
    let mut request = direct.request.clone();
    request.task_type = "__direct".to_owned();
    let query = GoRouteQuery {
        owner_id: direct.owner_id,
        machine_id: direct.machine_id,
        request,
        intents: vec![direct.intent.clone()],
        actor: direct.actor,
        now: direct.now,
        stale: direct.stale,
        force_busy: Vec::new(),
        schedule_rules: None,
    };
    let mut savepoint = conn.begin().await?; // db::begin: savepoint
    let result = select_named_route_locked_inner(
        &mut savepoint,
        &query,
        None,
        context,
        RouteShape::Direct {
            harness: &direct.harness,
            model: &direct.model,
            effort: direct.effort.as_deref(),
        },
        false,
    )
    .await;
    if let Err(error) = savepoint.rollback().await {
        return Err(GoAccountError::Db(error));
    }
    let selected = result?;
    Ok(preview_from_result(selected, &query.request))
}

/// Параметры повторной проверки уже закреплённой пары Go.
pub struct PinnedAssessment<'a> {
    pub query: &'a GoRouteQuery,
    pub choice: &'a AuthorizedGoChoice,
    pub intent: &'a AccountIntent,
    pub effort: &'a str,
    pub approval: Option<&'a ExplicitApprovalUse>,
    pub bypass_soft_threshold: bool,
    pub context: &'a NamedValidationContext,
}

/// Повторная проверка уже закреплённой пары до выхода из очереди или выдачи:
/// никакой подмены другим аккаунтом; мягкий порог снимается только явным
/// «Запустить сейчас», права и известные блокировки остаются.
pub async fn assess_pinned_go_in_tx(
    conn: &mut PgConnection,
    assessment: PinnedAssessment<'_>,
) -> Result<GoRoutePreview, GoAccountError> {
    let PinnedAssessment {
        query,
        choice,
        intent,
        effort,
        approval,
        bypass_soft_threshold,
        context,
    } = assessment;
    let mut query = query.clone();
    query.intents = vec![intent.clone()];
    let selected = select_named_route_locked_inner(
        &mut *conn,
        &query,
        approval,
        context,
        RouteShape::Pinned { choice, effort },
        bypass_soft_threshold,
    )
    .await?;
    Ok(preview_from_result(selected, &query.request))
}

struct ResolvedPlaceGo<'a> {
    owner_id: Uuid,
    machine_id: Uuid,
    choice: AuthorizedGoChoice,
    intent: AccountIntent,
    basis: SelectionBasis,
    effort: String,
    actor: Actor,
    origin: NamedPolicyOrigin,
    approval: Option<ExplicitApprovalUse>,
    template: NewConversation,
    initial: InitialGoInput,
    limits: LimitsConfig,
    registry: &'a Registry,
    correlation_id: Uuid,
    context: &'a NamedValidationContext,
    turn_cost: u8,
    candidates: Vec<CandidateTrace>,
}

async fn place_resolved_chat_in_tx(
    conn: &mut PgConnection,
    resolved: ResolvedPlaceGo<'_>,
) -> Result<PlacedGoChat, GoAccountError> {
    let ResolvedPlaceGo {
        owner_id,
        machine_id,
        choice,
        intent,
        basis,
        effort,
        actor,
        origin,
        approval,
        mut template,
        initial,
        limits,
        registry,
        correlation_id,
        context,
        turn_cost,
        candidates,
    } = resolved;
    let approval_use = approval.as_ref();
    if approval_use.is_some() && intent == AccountIntent::Auto {
        return Err(GoAccountError::Policy(GoPolicyError::ApprovalConflict(
            "approval cannot authorize auto",
        )));
    }
    if let Some(use_) = approval_use {
        if !matches!(actor, Actor::Delegate { .. }) {
            return Err(GoAccountError::Policy(GoPolicyError::ApprovalConflict(
                "approval_requires_delegate",
            )));
        }
        let Some(parent) = template.parent else {
            return Err(GoAccountError::Policy(GoPolicyError::ApprovalConflict(
                "approval_requester_missing",
            )));
        };
        if parent.id != use_.requester_conversation_id {
            return Err(GoAccountError::Policy(GoPolicyError::ApprovalConflict(
                "approval_requester_mismatch",
            )));
        }
    }
    let turn = NamedTurnContext::placement(owner_id, actor, origin, &intent, approval_use)?;
    let named_context = context.clone().with_turn(Some(turn));
    template.owner_id = owner_id;
    template.machine_id = machine_id;
    template.harness = choice.harness.clone();
    template.model = choice.model.clone();
    template.effort = effort;
    template.start = true;
    let created = crate::go_named::create_chat_in_tx(
        conn,
        template,
        &choice,
        limits,
        correlation_id,
        registry,
        &named_context,
    )
    .await?;
    let Some(started) = created.execution.as_ref() else {
        return Err(GoAccountError::Invalid("chat_not_started"));
    };
    let start_command_id = started.command_id;
    let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    let submit = SubmitInput {
        owner_id,
        conversation_id: created.conversation_id,
        idempotency_key: initial.idempotency_key.clone(),
        content: initial.content.clone(),
        received_at: initial.received_at,
        correlation_id,
        origin: initial.origin.clone(),
    };
    let submitted =
        crate::go_named::submit_input_in_tx(conn, &submit, &choice, now, &named_context).await?;
    let pair = QuotaPair::new(GO_SUBSCRIPTION, &choice.account)
        .map_err(|_| GoAccountError::Invalid("turn_pair"))?;
    let registration = TurnRegistration {
        turn_id: submitted.command_id,
        owner_id,
        conversation_id: created.conversation_id,
        harness: choice.harness.clone(),
        pair,
        billing: match choice.pricing {
            GoPricing::Paid => TurnBilling::Paid,
            GoPricing::Free => TurnBilling::Free,
        },
    };
    let assignment =
        match quota_turns::register_turn_assignment_in_tx(conn, &registration, now).await {
            Ok(TurnRegistrationOutcome::Created(assignment))
            | Ok(TurnRegistrationOutcome::Replayed(assignment)) => assignment,
            Err(TurnAssignmentError::Db(error)) => return Err(GoAccountError::Db(error)),
            Err(_) => return Err(GoAccountError::Invalid("turn_assignment")),
        };
    if let Some(use_) = approval_use {
        go_policy::consume_explicit_approval_in_tx(
            conn,
            owner_id,
            &ApprovalConsumption {
                approval_id: use_.approval_id,
                conversation_id: created.conversation_id,
                turn_command_id: submitted.command_id,
                start_command_id: Some(start_command_id),
            },
            now,
        )
        .await?;
    }
    Ok(PlacedGoChat {
        created,
        submitted,
        choice,
        intent,
        basis,
        assignment,
        approval_id: approval_use.map(|use_| use_.approval_id),
        turn_cost,
        candidates,
    })
}

pub async fn place_new_chat_in_tx(
    conn: &mut PgConnection,
    request: PlaceGoChatRequest<'_>,
) -> Result<PlacedGoChat, GoAccountError> {
    let PlaceGoChatRequest {
        query,
        origin,
        approval,
        mut template,
        initial,
        limits,
        registry,
        correlation_id,
        context,
    } = request;
    let selected =
        select_named_route_locked_in_tx(conn, &query, approval.as_ref(), context).await?;
    let candidates = build_traces(
        &selected.policy,
        &query.request,
        &selected.selections,
        &selected.route,
    );
    let (decision, selected_choice) = match selected.route {
        Ok(value) => value,
        Err(error) => return Err(GoAccountError::Route(error)),
    };
    let Some(selected_choice) = selected_choice else {
        return Err(GoAccountError::LegacySelected);
    };
    if template.instruction_profile.is_none() {
        template.instruction_profile = decision.preset.clone();
    }
    let placement_context = context
        .clone()
        .with_expected_minutes(Some(decision.expected_minutes));
    place_resolved_chat_in_tx(
        conn,
        ResolvedPlaceGo {
            owner_id: query.owner_id,
            machine_id: query.machine_id,
            choice: selected_choice.choice,
            intent: selected_choice.intent,
            basis: selected_choice.basis,
            effort: decision.effort,
            actor: query.actor,
            origin,
            approval,
            template,
            initial,
            limits,
            registry,
            correlation_id,
            context: &placement_context,
            turn_cost: selected.turn_cost,
            candidates,
        },
    )
    .await
}

/// Разместить уже выбранную и закреплённую пару Go без нового выбора:
/// объявление, цена, профиль, права, лимиты, возможность и квота проверяются
/// заново под блокировками точно для этой пары.
pub async fn place_pinned_chat_in_tx(
    conn: &mut PgConnection,
    request: PlacePinnedGoChatRequest<'_>,
) -> Result<PlacedGoChat, GoAccountError> {
    place_pinned_chat_inner(conn, request, None, false, None).await
}

/// Вариант для маршрутного запуска: сохраняет кандидата политики и проброс
/// мягкого порога «Запустить сейчас». Существующий публичный вход не меняется.
pub async fn place_pinned_chat_for_route_in_tx(
    conn: &mut PgConnection,
    request: PlacePinnedGoChatRequest<'_>,
    route: Option<&PinnedRoute>,
    bypass_soft_threshold: bool,
    routing_stale: Option<Duration>,
) -> Result<PlacedGoChat, GoAccountError> {
    place_pinned_chat_inner(conn, request, route, bypass_soft_threshold, routing_stale).await
}

async fn place_pinned_chat_inner(
    conn: &mut PgConnection,
    request: PlacePinnedGoChatRequest<'_>,
    route: Option<&PinnedRoute>,
    bypass_soft_threshold: bool,
    routing_stale: Option<Duration>,
) -> Result<PlacedGoChat, GoAccountError> {
    let PlacePinnedGoChatRequest {
        owner_id,
        machine_id,
        choice,
        intent,
        basis: _,
        effort,
        actor,
        origin,
        approval,
        template,
        initial,
        limits,
        registry,
        correlation_id,
        context,
        turn_cost: _,
        candidates: _,
    } = request;
    let context = context
        .clone()
        .with_bypass_soft_threshold(bypass_soft_threshold);
    if owner_id.is_nil()
        || machine_id.is_nil()
        || choice.owner_id != owner_id
        || choice.machine_id != machine_id
    {
        return Err(GoAccountError::Invalid("placement_subject"));
    }
    if approval.is_some() && matches!(intent, AccountIntent::Auto) {
        return Err(GoAccountError::Policy(GoPolicyError::ApprovalConflict(
            "approval cannot authorize auto",
        )));
    }
    crate::conversations::lock_owner(&mut *conn, owner_id).await?;
    let machine: Option<Uuid> =
        sqlx::query_scalar("select id from machines where id=$1 and owner_id=$2 for no key update")
            .bind(machine_id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    if machine.is_none() {
        return Err(GoAccountError::Invalid("machine_not_found"));
    }
    crate::go_accounts::prelock_machine_accounts_in_tx(
        &mut *conn,
        owner_id,
        machine_id,
        std::slice::from_ref(&choice.account),
    )
    .await?;
    if !registry.has_capability(machine_id, crate::session::CAPABILITY_GO_EXECUTION_V1) {
        return Err(GoAccountError::Named(NamedError::PolicyDenied(
            "capability_missing",
        )));
    }
    if let Some(route) = route {
        route.verify_in_tx(&mut *conn, owner_id).await?;
    }
    let task_type = route
        .map(|route| route.task_type.clone())
        .unwrap_or_else(|| "__direct".to_owned());
    let level = route.and_then(|route| route.level.clone());
    let query = GoRouteQuery {
        owner_id,
        machine_id,
        request: RouteRequest {
            task_type,
            level,
            parent_harness: choice.harness.clone(),
            parent_mode: "default".to_owned(),
            explicit_mode: template.permission_mode.clone(),
            workdir: template.workdir.clone(),
            remote: false,
        },
        intents: vec![intent.clone()],
        actor,
        now: Utc::now(),
        stale: routing_stale.unwrap_or(context.stale_after),
        force_busy: Vec::new(),
        schedule_rules: None,
    };
    let preview = assess_pinned_go_in_tx(
        &mut *conn,
        PinnedAssessment {
            query: &query,
            choice: &choice,
            intent: &intent,
            effort: &effort,
            approval: approval.as_ref(),
            bypass_soft_threshold,
            context: &context,
        },
    )
    .await?;
    let decision = preview.decision.map_err(GoAccountError::Route)?;
    let context = context.with_expected_minutes(Some(decision.expected_minutes));
    let selected = preview
        .selected_choice
        .as_ref()
        .ok_or(GoAccountError::Named(NamedError::DeclarationChanged(
            "pinned_choice",
        )))?;
    if selected != &choice || preview.selected_intent.as_ref() != Some(&intent) {
        return Err(GoAccountError::Named(NamedError::DeclarationChanged(
            "pinned_choice",
        )));
    }
    let basis =
        preview
            .selected_basis
            .ok_or(GoAccountError::Named(NamedError::DeclarationChanged(
                "pinned_choice",
            )))?;
    place_resolved_chat_in_tx(
        conn,
        ResolvedPlaceGo {
            owner_id,
            machine_id,
            choice,
            intent,
            basis,
            effort,
            actor,
            origin,
            approval,
            template,
            initial,
            limits,
            registry,
            correlation_id,
            context: &context,
            turn_cost: preview.turn_cost,
            candidates: preview.candidates,
        },
    )
    .await
}

/// Разместить именованный чат владельца. Вызывающий уже открыл транзакцию
/// владельца; выбор и проверка объявлений идут в ней под общими замками, а
/// создание чата не добавляет первого ввода.
pub async fn place_owner_chat_in_tx(
    conn: &mut PgConnection,
    request: PlaceOwnerGoChatRequest<'_>,
) -> Result<PlacedOwnerGoChat, GoAccountError> {
    let PlaceOwnerGoChatRequest {
        selection,
        mut template,
        limits,
        registry,
        correlation_id,
        context,
    } = request;
    let selected = match selection {
        OwnerGoSelection::Route(query) => {
            select_named_route_locked_inner(conn, query, None, context, RouteShape::Policy, false)
                .await?
        }
        OwnerGoSelection::Direct(direct) => {
            let mut request = direct.request.clone();
            request.task_type = "__direct".to_owned();
            let query = GoRouteQuery {
                owner_id: direct.owner_id,
                machine_id: direct.machine_id,
                request,
                intents: vec![direct.intent.clone()],
                actor: direct.actor,
                now: direct.now,
                stale: direct.stale,
                force_busy: Vec::new(),
                schedule_rules: None,
            };
            select_named_route_locked_inner(
                conn,
                &query,
                None,
                context,
                RouteShape::Direct {
                    harness: &direct.harness,
                    model: &direct.model,
                    effort: direct.effort.as_deref(),
                },
                false,
            )
            .await?
        }
    };
    let (decision, selected_choice) = match selected.route {
        Ok(value) => value,
        Err(error) => return Err(GoAccountError::Route(error)),
    };
    let Some(selected_choice) = selected_choice else {
        return Ok(PlacedOwnerGoChat::Legacy { decision });
    };
    let owner_id = selected_choice.choice.owner_id;
    let machine_id = selected_choice.choice.machine_id;
    if template.instruction_profile.is_none() {
        template.instruction_profile = decision.preset.clone();
    }
    template.owner_id = owner_id;
    template.machine_id = machine_id;
    template.harness = selected_choice.choice.harness.clone();
    template.model = selected_choice.choice.model.clone();
    template.effort = decision.effort.clone();
    let turn = NamedTurnContext::placement(
        owner_id,
        Actor::Owner,
        NamedPolicyOrigin::NewChat,
        &selected_choice.intent,
        None,
    )?;
    let named_context = context.clone().with_turn(Some(turn));
    let created = crate::go_named::create_chat_in_tx(
        conn,
        template,
        &selected_choice.choice,
        limits,
        correlation_id,
        registry,
        &named_context,
    )
    .await?;
    Ok(PlacedOwnerGoChat::Named { created, decision })
}

async fn submit_go_input_with_owner_hash_in_tx(
    conn: &mut PgConnection,
    request: SubmitGoInputRequest<'_>,
    owner_request_hash: Option<&[u8]>,
) -> Result<SubmittedInput, GoAccountError> {
    let SubmitGoInputRequest {
        input: req,
        choice,
        actor,
        origin,
        intent,
        approval,
        target_effort,
        context,
    } = request;
    if req.owner_id != choice.owner_id || req.owner_id.is_nil() {
        return Err(GoAccountError::Invalid("input_owner"));
    }
    match &intent {
        AccountIntent::Absent => return Err(GoAccountError::Invalid("legacy_intent")),
        AccountIntent::Explicit(target) if target != &choice.account => {
            return Err(GoAccountError::Invalid("explicit_account_mismatch"));
        }
        _ => {}
    }
    if approval.is_some() && matches!(intent, AccountIntent::Auto) {
        return Err(GoAccountError::Policy(GoPolicyError::ApprovalConflict(
            "approval cannot authorize auto",
        )));
    }
    crate::conversations::lock_owner(&mut *conn, choice.owner_id).await?;
    let machine: Option<Uuid> =
        sqlx::query_scalar("select id from machines where id=$1 and owner_id=$2 for no key update")
            .bind(choice.machine_id)
            .bind(choice.owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    if machine.is_none() {
        return Err(GoAccountError::Invalid("machine_not_found"));
    }
    crate::go_usage::lock_poll_pair_in_tx(&mut *conn, choice.owner_id, &choice.account).await?;
    let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    let turn =
        NamedTurnContext::placement(choice.owner_id, actor, origin, &intent, approval.as_ref())?;
    let named_context = context.clone().with_turn(Some(turn));
    let submitted = match owner_request_hash {
        Some(owner_request_hash) => {
            crate::go_named::submit_owner_input_with_effort_in_tx(
                conn,
                &req,
                choice,
                now,
                &named_context,
                target_effort.as_deref(),
                owner_request_hash,
            )
            .await?
        }
        None => {
            crate::go_named::submit_input_with_effort_in_tx(
                conn,
                &req,
                choice,
                now,
                &named_context,
                target_effort.as_deref(),
            )
            .await?
        }
    };
    let pair = QuotaPair::new(GO_SUBSCRIPTION, &choice.account)
        .map_err(|_| GoAccountError::Invalid("turn_pair"))?;
    let registration = TurnRegistration {
        turn_id: submitted.command_id,
        owner_id: choice.owner_id,
        conversation_id: req.conversation_id,
        harness: choice.harness.clone(),
        pair,
        billing: match choice.pricing {
            GoPricing::Paid => TurnBilling::Paid,
            GoPricing::Free => TurnBilling::Free,
        },
    };
    match quota_turns::register_turn_assignment_in_tx(conn, &registration, now).await {
        Ok(TurnRegistrationOutcome::Created(_)) | Ok(TurnRegistrationOutcome::Replayed(_)) => {}
        Err(TurnAssignmentError::Db(error)) => return Err(GoAccountError::Db(error)),
        Err(_) => return Err(GoAccountError::Invalid("turn_assignment")),
    }
    if let Some(use_) = approval.as_ref() {
        go_policy::consume_explicit_approval_in_tx(
            conn,
            choice.owner_id,
            &ApprovalConsumption {
                approval_id: use_.approval_id,
                conversation_id: req.conversation_id,
                turn_command_id: submitted.command_id,
                start_command_id: None,
            },
            now,
        )
        .await?;
    }
    Ok(submitted)
}

pub async fn submit_go_input_in_tx(
    conn: &mut PgConnection,
    request: SubmitGoInputRequest<'_>,
) -> Result<SubmittedInput, GoAccountError> {
    submit_go_input_with_owner_hash_in_tx(conn, request, None).await
}

pub async fn submit_owner_go_input_in_tx(
    conn: &mut PgConnection,
    request: SubmitGoInputRequest<'_>,
    owner_request_hash: &[u8],
) -> Result<SubmittedInput, GoAccountError> {
    submit_go_input_with_owner_hash_in_tx(conn, request, Some(owner_request_hash)).await
}

#[cfg(test)]
mod task482_tests;

#[cfg(test)]
mod tests;
