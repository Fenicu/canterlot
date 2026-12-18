//! Выбор и транзакционное назначение именованной пары OpenCode Go: предпросмотр
//! без записи, модель прав и проверка привязки до фактической выдачи.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use canterlot_proto::limits::valid_account;
use chrono::{DateTime, Utc};
use serde_json::Value;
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

#[derive(Clone, Debug)]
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

#[derive(Clone, Debug)]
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
pub struct GoRoutePreview {
    pub policy_revision: i64,
    pub turn_cost: u8,
    pub decision: Result<Decision, RouteError>,
    pub candidates: Vec<CandidateTrace>,
    pub selected_choice: Option<AuthorizedGoChoice>,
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
}

struct NamedRouteResult {
    policy: Policy,
    revision: i64,
    turn_cost: u8,
    route: Result<(Decision, Option<NamedSelectedChoice>), RouteError>,
    selections: NamedRouteSelections,
}

fn effective_thresholds(policy: &Policy) -> EffectiveThresholds {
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

fn hard_access_from_failure(code: &str) -> Option<HardAccessBlock> {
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

async fn active_parallel_turns_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    harness: &str,
    model: &str,
    account: &str,
) -> Result<u64, sqlx::Error> {
    let count: i64 = sqlx::query_scalar(
        "select count(*) from quota_turn_assignments a
           join conversations c on c.id=a.conversation_id and c.owner_id=a.owner_id
           left join go_command_bindings b on b.command_id=a.turn_id
          where a.owner_id=$1 and a.subscription='opencode' and a.account=$2
            and a.harness=$3
            and a.state in ('assigned','active','uncertain')
            and coalesce(b.model, c.model)=$4
            and (b.command_id is null or (b.harness=$3 and b.account=$2))",
    )
    .bind(owner_id)
    .bind(account)
    .bind(harness)
    .bind(model)
    .fetch_one(&mut *conn)
    .await?;
    Ok(u64::try_from(count).unwrap_or(0))
}

pub(crate) type ScheduleWindow = Option<(f64, DateTime<Utc>, Option<DateTime<Utc>>)>;

fn schedule_window_reading(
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
            let facts = match quota_lifecycle::load_selector_account_facts_in_tx(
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
            let hard_access = state
                .as_ref()
                .and_then(|state| state.last_failure.as_ref())
                .and_then(|failure| hard_access_from_failure(&failure.code));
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
    }
}

async fn select_named_route_locked_in_tx(
    conn: &mut PgConnection,
    query: &GoRouteQuery,
    approval: Option<&ExplicitApprovalUse>,
    context: &NamedValidationContext,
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
    let (policy, revision) = routing::load_policy(&mut *conn, query.owner_id).await?;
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
    };
    let build = build_named_selections_in_tx(&mut *conn, &selection_context).await?;
    let now = build.observed_at;
    let stale = query.stale.min(context.stale_after);
    let catalogs: std::collections::HashMap<String, HarnessCatalog> =
        routing::load_catalogs(&mut *conn, query.machine_id).await?;
    let whitelist = crate::session_tools::whitelist::view(&mut *conn, query.owner_id).await?;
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
            bypass_limits: false,
            exhausted: &exhausted,
            schedule_rules: query.schedule_rules,
        },
        &build.selections,
    );
    Ok(NamedRouteResult {
        policy,
        revision,
        turn_cost: build.turn_cost,
        route,
        selections: build.selections,
    })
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
    let mut traces = Vec::with_capacity(task.candidates.len());
    for (index, candidate) in task.candidates.iter().enumerate() {
        let selected_entry = selections
            .candidates
            .get(index)
            .and_then(|entry| entry.as_ref());
        let Some(selection) = selected_entry else {
            let (verdict, reason) = match decision {
                Ok((chosen, _))
                    if chosen.harness == candidate.harness
                        && chosen.model == candidate.model
                        && chosen.model == candidate.model =>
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
        let (verdict, reason) = match decision {
            Ok((chosen, _))
                if chosen.harness == candidate.harness
                    && resolved_model.as_deref().unwrap_or(&candidate.model)
                        == chosen.model.as_str()
                    && selected_account.is_some() =>
            {
                ("chosen".to_owned(), "account selected".to_owned())
            }
            Ok((chosen, _))
                if chosen.harness == candidate.harness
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
    let candidates = build_traces(
        &selected.policy,
        &query.request,
        &selected.selections,
        &selected.route,
    );
    let selected_choice = match &selected.route {
        Ok((_, selected)) => selected.as_ref().map(|choice| choice.choice.clone()),
        Err(_) => None,
    };
    Ok(GoRoutePreview {
        policy_revision: selected.revision,
        turn_cost: selected.turn_cost,
        decision: selected.route.map(|(decision, _)| decision),
        candidates,
        selected_choice,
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
    let approval_use = approval.as_ref();
    let selected = select_named_route_locked_in_tx(conn, &query, approval_use, context).await?;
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
    if approval_use.is_some() && selected_choice.intent == AccountIntent::Auto {
        return Err(GoAccountError::Policy(GoPolicyError::ApprovalConflict(
            "approval cannot authorize auto",
        )));
    }
    if let Some(use_) = approval_use {
        if !matches!(query.actor, Actor::Delegate { .. }) {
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
    let turn = NamedTurnContext::placement(
        query.owner_id,
        query.actor,
        origin,
        &selected_choice.intent,
        approval_use,
    )?;
    let named_context = context.clone().with_turn(Some(turn));
    let choice = selected_choice.choice;
    template.owner_id = query.owner_id;
    template.machine_id = query.machine_id;
    template.harness = choice.harness.clone();
    template.model = choice.model.clone();
    template.effort = decision.effort.clone();
    template.start = true;
    if template.instruction_profile.is_none() {
        template.instruction_profile = decision.preset.clone();
    }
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
        owner_id: query.owner_id,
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
        owner_id: query.owner_id,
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
            query.owner_id,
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
        intent: selected_choice.intent,
        basis: selected_choice.basis,
        assignment,
        approval_id: approval_use.map(|use_| use_.approval_id),
        turn_cost: selected.turn_cost,
        candidates,
    })
}

pub async fn submit_go_input_in_tx(
    conn: &mut PgConnection,
    request: SubmitGoInputRequest<'_>,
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
    let submitted = crate::go_named::submit_input_with_effort_in_tx(
        conn,
        &req,
        choice,
        now,
        &named_context,
        target_effort.as_deref(),
    )
    .await?;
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

#[cfg(test)]
mod tests;
