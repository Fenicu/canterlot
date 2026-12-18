//! Политика владельца для именованных аккаунтов OpenCode Go: постоянные права
//! пары, стоимость хода Авто, одноразовые одобрения и проверка действующего
//! согласия при размещении и выдаче.

use std::future::Future;
use std::pin::Pin;

use canterlot_proto::limits::valid_account;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::go_named::{AuthorizedGoChoice, GoPricing, NamedAuthority, NamedError};
use crate::pricing::PriceBook;
use crate::session_tools::go_selection::{AccountIntent, Actor, TurnCost};

pub const GO_PROVIDER: &str = "opencode";
pub const DEFAULT_TURN_COST: i16 = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountPermissionView {
    pub auto_enabled: bool,
    pub delegates_allowed: bool,
    pub revision: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnCostView {
    pub turn_cost: u8,
    pub revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct ExplicitApproval {
    pub approval_id: Uuid,
    pub owner_id: Uuid,
    pub operation_key: String,
    pub requested_by_conversation_id: Uuid,
    pub target_conversation_id: Option<Uuid>,
    pub machine_id: Uuid,
    pub harness: String,
    pub account: String,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
    pub account_revision: i64,
    pub catalog_generation: i64,
    pub model: String,
    pub pricing: String,
    pub state: String,
    pub requested_at: DateTime<Utc>,
    pub decided_at: Option<DateTime<Utc>>,
    pub consumed_at: Option<DateTime<Utc>>,
    pub consumed_conversation_id: Option<Uuid>,
    pub consumed_turn_id: Option<Uuid>,
    pub consumed_start_command_id: Option<Uuid>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplicitApprovalRequest {
    pub requester_conversation_id: Uuid,
    pub operation_key: String,
    pub target_conversation_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplicitApprovalUse {
    pub approval_id: Uuid,
    pub requester_conversation_id: Uuid,
    pub operation_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalConsumption {
    pub approval_id: Uuid,
    pub conversation_id: Uuid,
    pub turn_command_id: Uuid,
    pub start_command_id: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamedPolicyActor {
    Owner,
    Delegate,
}

impl NamedPolicyActor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Delegate => "delegate",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "owner" => Some(Self::Owner),
            "delegate" => Some(Self::Delegate),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamedPolicyOrigin {
    NewChat,
    Continuation,
    Schedule,
    Tool,
    Native,
}

impl NamedPolicyOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NewChat => "new_chat",
            Self::Continuation => "continuation",
            Self::Schedule => "schedule",
            Self::Tool => "tool",
            Self::Native => "native",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "new_chat" => Some(Self::NewChat),
            "continuation" => Some(Self::Continuation),
            "schedule" => Some(Self::Schedule),
            "tool" => Some(Self::Tool),
            "native" => Some(Self::Native),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamedPolicyIntent {
    Explicit,
    Auto,
}

impl NamedPolicyIntent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Auto => "auto",
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "explicit" => Some(Self::Explicit),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedTurnContext {
    pub owner_id: Uuid,
    pub actor: NamedPolicyActor,
    pub origin: NamedPolicyOrigin,
    pub intent: NamedPolicyIntent,
    pub approval_id: Option<Uuid>,
    pub approval_requester_id: Option<Uuid>,
    pub approval_operation_key: Option<String>,
    pub can_request_approval: bool,
    pub persisted_command_id: Option<Uuid>,
    /// Точная ранее принятая команда, из политики которой выведено продолжение.
    pub accepted_command_id: Option<Uuid>,
}

impl NamedTurnContext {
    pub fn placement(
        owner_id: Uuid,
        actor: Actor,
        origin: NamedPolicyOrigin,
        intent: &AccountIntent,
        approval: Option<&ExplicitApprovalUse>,
    ) -> Result<Self, GoPolicyError> {
        if owner_id.is_nil() {
            return Err(GoPolicyError::Invalid("owner_id"));
        }
        if matches!(intent, AccountIntent::Absent) {
            return Err(GoPolicyError::Invalid("legacy_intent"));
        }
        let (policy_actor, can_request_approval) = match actor {
            Actor::Owner => (NamedPolicyActor::Owner, false),
            Actor::Delegate {
                can_request_approval,
            } => (NamedPolicyActor::Delegate, can_request_approval),
        };
        let policy_intent = match intent {
            AccountIntent::Explicit(_) => NamedPolicyIntent::Explicit,
            AccountIntent::Auto => NamedPolicyIntent::Auto,
            AccountIntent::Absent => unreachable!(),
        };
        Ok(Self {
            owner_id,
            actor: policy_actor,
            origin,
            intent: policy_intent,
            approval_id: approval.map(|use_| use_.approval_id),
            approval_requester_id: approval.map(|use_| use_.requester_conversation_id),
            approval_operation_key: approval.map(|use_| use_.operation_key.clone()),
            can_request_approval,
            persisted_command_id: None,
            accepted_command_id: None,
        })
    }

    pub fn internal_continuation(
        owner_id: Uuid,
        actor: NamedPolicyActor,
        intent: NamedPolicyIntent,
        accepted_command_id: Uuid,
    ) -> Self {
        Self {
            owner_id,
            actor,
            origin: NamedPolicyOrigin::Continuation,
            intent,
            approval_id: None,
            approval_requester_id: None,
            approval_operation_key: None,
            can_request_approval: false,
            persisted_command_id: None,
            accepted_command_id: Some(accepted_command_id),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GoPolicyError {
    #[error("invalid policy input: {0}")]
    Invalid(&'static str),
    #[error("policy revision conflict: {0}")]
    Conflict(i64),
    #[error("approval conflict: {0}")]
    ApprovalConflict(&'static str),
    #[error("approval not found")]
    ApprovalNotFound,
    #[error("conversation not found")]
    ConversationNotFound,
    #[error("database error")]
    Db(#[from] sqlx::Error),
}

async fn lock_writer(conn: &mut PgConnection, owner_id: Uuid) -> Result<(), sqlx::Error> {
    crate::conversations::lock_owner(&mut *conn, owner_id).await
}

pub async fn load_account_permissions_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
) -> Result<AccountPermissionView, GoPolicyError> {
    if owner_id.is_nil() || !valid_account(account) {
        return Err(GoPolicyError::Invalid("account_permission_key"));
    }
    let row: Option<(bool, bool, i64)> = sqlx::query_as(
        "select auto_enabled, delegates_allowed, revision
           from go_account_permissions
          where owner_id=$1 and provider=$2 and account=$3",
    )
    .bind(owner_id)
    .bind(GO_PROVIDER)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match row {
        Some((auto_enabled, delegates_allowed, revision)) => AccountPermissionView {
            auto_enabled,
            delegates_allowed,
            revision,
        },
        None => AccountPermissionView {
            auto_enabled: false,
            delegates_allowed: false,
            revision: 0,
        },
    })
}

pub async fn save_account_permissions_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    auto_enabled: bool,
    delegates_allowed: bool,
    base_revision: i64,
    now: DateTime<Utc>,
) -> Result<AccountPermissionView, GoPolicyError> {
    if owner_id.is_nil() || !valid_account(account) || base_revision < 0 {
        return Err(GoPolicyError::Invalid("account_permission_input"));
    }
    lock_writer(&mut *conn, owner_id).await?;
    let existing: Option<i64> = sqlx::query_scalar(
        "select revision from go_account_permissions
          where owner_id=$1 and provider=$2 and account=$3 for update",
    )
    .bind(owner_id)
    .bind(GO_PROVIDER)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    let current = existing.unwrap_or(0);
    if base_revision != current {
        return Err(GoPolicyError::Conflict(current));
    }
    let revision = if existing.is_some() {
        sqlx::query_scalar(
            "update go_account_permissions
                set auto_enabled=$4, delegates_allowed=$5, revision=revision+1,
                    updated_at=$6
              where owner_id=$1 and provider=$2 and account=$3
              returning revision",
        )
        .bind(owner_id)
        .bind(GO_PROVIDER)
        .bind(account)
        .bind(auto_enabled)
        .bind(delegates_allowed)
        .bind(now)
        .fetch_one(&mut *conn)
        .await?
    } else {
        sqlx::query_scalar(
            "insert into go_account_permissions
               (owner_id, provider, account, auto_enabled, delegates_allowed, revision, updated_at)
             values ($1,$2,$3,$4,$5,1,$6)
             returning revision",
        )
        .bind(owner_id)
        .bind(GO_PROVIDER)
        .bind(account)
        .bind(auto_enabled)
        .bind(delegates_allowed)
        .bind(now)
        .fetch_one(&mut *conn)
        .await?
    };
    if !delegates_allowed {
        sqlx::query(
            "update go_explicit_approvals
                set state='revoked', decided_at=coalesce(decided_at,$3), updated_at=$3
              where owner_id=$1 and account=$2 and state in ('pending','granted','consumed')",
        )
        .bind(owner_id)
        .bind(account)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    }
    Ok(AccountPermissionView {
        auto_enabled,
        delegates_allowed,
        revision,
    })
}

pub async fn load_turn_cost_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<TurnCostView, GoPolicyError> {
    if owner_id.is_nil() {
        return Err(GoPolicyError::Invalid("owner_id"));
    }
    let row: Option<(i16, i64)> =
        sqlx::query_as("select turn_cost, revision from go_selection_settings where owner_id=$1")
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(match row {
        Some((turn_cost, revision)) => TurnCostView {
            turn_cost: u8::try_from(turn_cost).map_err(|_| GoPolicyError::Invalid("turn_cost"))?,
            revision,
        },
        None => TurnCostView {
            turn_cost: TurnCost::default().get(),
            revision: 0,
        },
    })
}

pub async fn save_turn_cost_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    turn_cost: i16,
    base_revision: i64,
    now: DateTime<Utc>,
) -> Result<TurnCostView, GoPolicyError> {
    if owner_id.is_nil() || base_revision < 0 {
        return Err(GoPolicyError::Invalid("turn_cost"));
    }
    let cost = TurnCost::new(turn_cost).map_err(|_| GoPolicyError::Invalid("turn_cost"))?;
    lock_writer(&mut *conn, owner_id).await?;
    let existing: Option<i64> = sqlx::query_scalar(
        "select revision from go_selection_settings where owner_id=$1 for update",
    )
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let current = existing.unwrap_or(0);
    if base_revision != current {
        return Err(GoPolicyError::Conflict(current));
    }
    let revision = if existing.is_some() {
        sqlx::query_scalar(
            "update go_selection_settings
                set turn_cost=$2, revision=revision+1, updated_at=$3
              where owner_id=$1 returning revision",
        )
        .bind(owner_id)
        .bind(i16::from(cost.get()))
        .bind(now)
        .fetch_one(&mut *conn)
        .await?
    } else {
        sqlx::query_scalar(
            "insert into go_selection_settings(owner_id, turn_cost, revision, updated_at)
             values($1,$2,1,$3) returning revision",
        )
        .bind(owner_id)
        .bind(i16::from(cost.get()))
        .bind(now)
        .fetch_one(&mut *conn)
        .await?
    };
    Ok(TurnCostView {
        turn_cost: cost.get(),
        revision,
    })
}

async fn validate_owner_conversation(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("select exists(select 1 from conversations where id=$1 and owner_id=$2)")
        .bind(conversation_id)
        .bind(owner_id)
        .fetch_one(&mut *conn)
        .await
}

async fn load_approval_for_update_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    approval_id: Uuid,
) -> Result<Option<ExplicitApproval>, sqlx::Error> {
    sqlx::query_as(
        "select * from go_explicit_approvals
          where owner_id=$1 and approval_id=$2 for update",
    )
    .bind(owner_id)
    .bind(approval_id)
    .fetch_optional(&mut *conn)
    .await
}

fn valid_operation_key(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.chars().any(|ch| ch.is_control() || ch == '\0')
}

fn approval_matches_request(
    approval: &ExplicitApproval,
    request: &ExplicitApprovalRequest,
    choice: &AuthorizedGoChoice,
) -> bool {
    approval.requested_by_conversation_id == request.requester_conversation_id
        && approval.operation_key == request.operation_key
        && approval.target_conversation_id == request.target_conversation_id
        && approval_matches_choice(approval, choice)
}

pub async fn request_explicit_approval_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    request: &ExplicitApprovalRequest,
    choice: &AuthorizedGoChoice,
    now: DateTime<Utc>,
) -> Result<ExplicitApproval, GoPolicyError> {
    if owner_id.is_nil()
        || owner_id != choice.owner_id
        || request.requester_conversation_id.is_nil()
        || !valid_operation_key(&request.operation_key)
        || request.target_conversation_id == Some(Uuid::nil())
    {
        return Err(GoPolicyError::Invalid("approval_request"));
    }
    choice
        .validate_shape()
        .map_err(|_| GoPolicyError::Invalid("approval_choice"))?;
    if !validate_owner_conversation(&mut *conn, owner_id, request.requester_conversation_id).await?
    {
        return Err(GoPolicyError::ConversationNotFound);
    }
    if let Some(target) = request.target_conversation_id
        && !validate_owner_conversation(&mut *conn, owner_id, target).await?
    {
        return Err(GoPolicyError::ConversationNotFound);
    }
    lock_writer(&mut *conn, owner_id).await?;
    let existing: Option<ExplicitApproval> = sqlx::query_as(
        "select * from go_explicit_approvals
          where owner_id=$1 and operation_key=$2 for update",
    )
    .bind(owner_id)
    .bind(&request.operation_key)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(existing) = existing {
        return if approval_matches_request(&existing, request, choice) {
            Ok(existing)
        } else {
            Err(GoPolicyError::ApprovalConflict("operation_conflict"))
        };
    }
    let approval_id = Uuid::now_v7();
    let row: ExplicitApproval = sqlx::query_as(
        "insert into go_explicit_approvals
           (approval_id, owner_id, operation_key, requested_by_conversation_id,
            target_conversation_id, machine_id, harness, account, profile_id,
            binding_revision, account_revision, catalog_generation, model, pricing,
            state, requested_at, decided_at, consumed_at, consumed_conversation_id,
            consumed_turn_id, consumed_start_command_id, updated_at)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,'pending',$15,
                 null,null,null,null,null,$15)
         returning *",
    )
    .bind(approval_id)
    .bind(owner_id)
    .bind(&request.operation_key)
    .bind(request.requester_conversation_id)
    .bind(request.target_conversation_id)
    .bind(choice.machine_id)
    .bind(&choice.harness)
    .bind(&choice.account)
    .bind(choice.profile_id)
    .bind(choice.binding_revision)
    .bind(choice.account_revision)
    .bind(choice.catalog_generation)
    .bind(&choice.model)
    .bind(choice.pricing.as_str())
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    Ok(row)
}

pub async fn decide_explicit_approval_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    approval_id: Uuid,
    grant: bool,
    now: DateTime<Utc>,
) -> Result<ExplicitApproval, GoPolicyError> {
    if owner_id.is_nil() || approval_id.is_nil() {
        return Err(GoPolicyError::Invalid("approval_decision"));
    }
    lock_writer(&mut *conn, owner_id).await?;
    let Some(existing) = load_approval_for_update_in_tx(&mut *conn, owner_id, approval_id).await?
    else {
        return Err(GoPolicyError::ApprovalNotFound);
    };
    match existing.state.as_str() {
        "pending" => {}
        "granted" if grant => return Ok(existing),
        "revoked" if !grant => return Ok(existing),
        _ => {
            return Err(GoPolicyError::ApprovalConflict("approval already decided"));
        }
    }
    let state = if grant { "granted" } else { "revoked" };
    let row: ExplicitApproval = sqlx::query_as(
        "update go_explicit_approvals
            set state=$3, decided_at=$4, updated_at=$4
          where owner_id=$1 and approval_id=$2 and state='pending'
          returning *",
    )
    .bind(owner_id)
    .bind(approval_id)
    .bind(state)
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    Ok(row)
}

pub async fn revoke_explicit_approval_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    approval_id: Uuid,
    now: DateTime<Utc>,
) -> Result<ExplicitApproval, GoPolicyError> {
    if owner_id.is_nil() || approval_id.is_nil() {
        return Err(GoPolicyError::Invalid("approval_revoke"));
    }
    lock_writer(&mut *conn, owner_id).await?;
    let Some(existing) = load_approval_for_update_in_tx(&mut *conn, owner_id, approval_id).await?
    else {
        return Err(GoPolicyError::ApprovalNotFound);
    };
    if existing.state == "revoked" {
        return Ok(existing);
    }
    let row: ExplicitApproval = sqlx::query_as(
        "update go_explicit_approvals
            set state='revoked', decided_at=coalesce(decided_at,$3), updated_at=$3
          where owner_id=$1 and approval_id=$2
          returning *",
    )
    .bind(owner_id)
    .bind(approval_id)
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    Ok(row)
}

pub async fn consume_explicit_approval_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    consumption: &ApprovalConsumption,
    now: DateTime<Utc>,
) -> Result<ExplicitApproval, GoPolicyError> {
    if owner_id.is_nil()
        || consumption.approval_id.is_nil()
        || consumption.conversation_id.is_nil()
        || consumption.turn_command_id.is_nil()
        || consumption.start_command_id == Some(Uuid::nil())
    {
        return Err(GoPolicyError::Invalid("approval_consume"));
    }
    lock_writer(&mut *conn, owner_id).await?;
    let Some(existing) =
        load_approval_for_update_in_tx(&mut *conn, owner_id, consumption.approval_id).await?
    else {
        return Err(GoPolicyError::ApprovalNotFound);
    };
    if existing.state != "granted" {
        return Err(GoPolicyError::ApprovalConflict("approval not granted"));
    }
    if existing
        .target_conversation_id
        .is_some_and(|target| target != consumption.conversation_id)
    {
        return Err(GoPolicyError::ApprovalConflict("approval target changed"));
    }
    let row: ExplicitApproval = sqlx::query_as(
        "update go_explicit_approvals
            set state='consumed', consumed_at=$3, consumed_conversation_id=$4,
                consumed_turn_id=$5, consumed_start_command_id=$6,
                decided_at=coalesce(decided_at,$3), updated_at=$3
          where owner_id=$1 and approval_id=$2 and state='granted'
          returning *",
    )
    .bind(owner_id)
    .bind(consumption.approval_id)
    .bind(now)
    .bind(consumption.conversation_id)
    .bind(consumption.turn_command_id)
    .bind(consumption.start_command_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(row)
}

pub async fn load_explicit_approval_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    approval_id: Uuid,
) -> Result<Option<ExplicitApproval>, GoPolicyError> {
    if owner_id.is_nil() || approval_id.is_nil() {
        return Err(GoPolicyError::Invalid("approval_key"));
    }
    Ok(
        sqlx::query_as("select * from go_explicit_approvals where owner_id=$1 and approval_id=$2")
            .bind(owner_id)
            .bind(approval_id)
            .fetch_optional(&mut *conn)
            .await?,
    )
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

pub(crate) async fn load_command_turn_context_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<Option<NamedTurnContext>, sqlx::Error> {
    if command_id.is_nil() {
        return Ok(None);
    }
    let row: Option<(Uuid, String, String, String, Option<Uuid>)> = sqlx::query_as(
        "select owner_id, actor, origin, intent, approval_id
           from go_command_policies where command_id=$1",
    )
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((owner_id, actor, origin, intent, approval_id)) = row else {
        return Ok(None);
    };
    let Some(actor) = NamedPolicyActor::parse(&actor) else {
        return Ok(None);
    };
    let Some(origin) = NamedPolicyOrigin::parse(&origin) else {
        return Ok(None);
    };
    let Some(intent) = NamedPolicyIntent::parse(&intent) else {
        return Ok(None);
    };
    Ok(Some(NamedTurnContext {
        owner_id,
        actor,
        origin,
        intent,
        approval_id,
        approval_requester_id: None,
        approval_operation_key: None,
        can_request_approval: false,
        persisted_command_id: Some(command_id),
        accepted_command_id: None,
    }))
}

pub(crate) async fn persist_command_policy_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    owner_id: Uuid,
    conversation_id: Uuid,
    choice: &AuthorizedGoChoice,
    turn: &NamedTurnContext,
) -> Result<(), GoPolicyError> {
    if command_id.is_nil()
        || owner_id.is_nil()
        || conversation_id.is_nil()
        || turn.persisted_command_id.is_some()
        || turn.owner_id != owner_id
        || choice.owner_id != owner_id
    {
        return Err(GoPolicyError::Invalid("command_policy"));
    }
    if let Some(approval_id) = turn.approval_id {
        let approval = load_explicit_approval_in_tx(&mut *conn, owner_id, approval_id)
            .await?
            .ok_or(GoPolicyError::ApprovalNotFound)?;
        let scope_ok = match turn.origin {
            NamedPolicyOrigin::NewChat => approval.target_conversation_id.is_none(),
            _ => approval.target_conversation_id == Some(conversation_id),
        };
        if !approval_matches_choice(&approval, choice)
            || approval.state != "granted"
            || !scope_ok
            || turn.approval_requester_id != Some(approval.requested_by_conversation_id)
            || turn.approval_operation_key.as_deref() != Some(approval.operation_key.as_str())
        {
            return Err(GoPolicyError::ApprovalConflict(
                "approval does not pin this placement",
            ));
        }
    }
    sqlx::query(
        "insert into go_command_policies
           (command_id, owner_id, conversation_id, actor, origin, intent, approval_id)
         values ($1,$2,$3,$4,$5,$6,$7)",
    )
    .bind(command_id)
    .bind(owner_id)
    .bind(conversation_id)
    .bind(turn.actor.as_str())
    .bind(turn.origin.as_str())
    .bind(turn.intent.as_str())
    .bind(turn.approval_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[derive(Clone)]
pub struct PolicyNamedAuthority {
    price_book: PriceBook,
}

impl PolicyNamedAuthority {
    pub fn new(price_book: PriceBook) -> Self {
        Self { price_book }
    }

    pub fn price_of(&self, model: &str) -> GoPricing {
        if let Some(price) = self.price_book.price_of(model) {
            let free = price.input == 0
                && price.output == 0
                && price.cache_read.unwrap_or(0) == 0
                && price.cache_write.unwrap_or(0) == 0;
            if free {
                return GoPricing::Free;
            }
        }
        GoPricing::Paid
    }

    async fn authorize_turn_inner(
        &self,
        conn: &mut PgConnection,
        conversation_id: Uuid,
        choice: &AuthorizedGoChoice,
        turn: Option<&NamedTurnContext>,
    ) -> Result<(), NamedError> {
        let Some(turn) = turn else {
            return Err(NamedError::PolicyDenied("turn_context_missing"));
        };
        if conversation_id.is_nil() || choice.owner_id.is_nil() {
            return Err(NamedError::PolicyDenied("invalid_policy_subject"));
        }
        let (owner_id, actor, intent, approval_id, persisted) = if let Some(command_id) =
            turn.persisted_command_id
        {
            if turn.accepted_command_id.is_some() {
                return Err(NamedError::PolicyDenied("command_policy_mismatch"));
            }
            let row: Option<(Uuid, Uuid, String, String, String, Option<Uuid>)> = sqlx::query_as(
                "select owner_id, conversation_id, actor, origin, intent, approval_id
                           from go_command_policies where command_id=$1",
            )
            .bind(command_id)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((owner_id, policy_conversation, actor, origin, intent, approval_id)) = row
            else {
                return Err(NamedError::PolicyDenied("command_policy_missing"));
            };
            if owner_id != choice.owner_id
                || policy_conversation != conversation_id
                || turn.owner_id != owner_id
                || turn.approval_id != approval_id
                || NamedPolicyActor::parse(&actor).is_none()
                || NamedPolicyOrigin::parse(&origin).is_none()
            {
                return Err(NamedError::PolicyDenied("command_policy_mismatch"));
            }
            let actor = NamedPolicyActor::parse(&actor)
                .ok_or(NamedError::PolicyDenied("command_policy_actor"))?;
            let intent = NamedPolicyIntent::parse(&intent)
                .ok_or(NamedError::PolicyDenied("command_policy_intent"))?;
            (owner_id, actor, intent, approval_id, true)
        } else if let Some(command_id) = turn.accepted_command_id {
            if turn.owner_id != choice.owner_id || turn.approval_id.is_some() {
                return Err(NamedError::PolicyDenied("continuation_policy_mismatch"));
            }
            let row: Option<(Uuid, Uuid, String, String, String, Option<Uuid>)> = sqlx::query_as(
                "select owner_id, conversation_id, actor, origin, intent, approval_id
                   from go_command_policies where command_id=$1",
            )
            .bind(command_id)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((owner_id, policy_conversation, actor, origin, intent, _approval_id)) = row
            else {
                return Err(NamedError::PolicyDenied("accepted_command_missing"));
            };
            let accepted: bool = sqlx::query_scalar(
                "select exists(
                   select 1 from commands c
                     join inputs i on i.command_id=c.id
                    where c.id=$1 and c.conversation_id=$2 and c.kind='go_input'
                      and i.conversation_id=$2 and i.state='accepted')",
            )
            .bind(command_id)
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
            if !accepted {
                return Err(NamedError::PolicyDenied("accepted_command_missing"));
            }
            let actor = NamedPolicyActor::parse(&actor)
                .ok_or(NamedError::PolicyDenied("accepted_command_actor"))?;
            let intent = NamedPolicyIntent::parse(&intent)
                .ok_or(NamedError::PolicyDenied("accepted_command_intent"))?;
            if owner_id != choice.owner_id
                || policy_conversation != conversation_id
                || NamedPolicyOrigin::parse(&origin).is_none()
                || turn.actor != actor
                || turn.intent != intent
                || turn.origin != NamedPolicyOrigin::Continuation
            {
                return Err(NamedError::PolicyDenied("continuation_policy_mismatch"));
            }
            // Ранее выданное одобрение относится к своему ходу и не переносится на
            // новую операцию продолжения.
            (owner_id, actor, intent, None, false)
        } else {
            if turn.owner_id != choice.owner_id {
                return Err(NamedError::PolicyDenied("turn_owner_mismatch"));
            }
            (
                choice.owner_id,
                turn.actor,
                turn.intent,
                turn.approval_id,
                false,
            )
        };
        let perms = load_account_permissions_in_tx(&mut *conn, owner_id, &choice.account)
            .await
            .map_err(|error| match error {
                GoPolicyError::Db(error) => NamedError::Db(error),
                _ => NamedError::PolicyDenied("permissions_unavailable"),
            })?;
        if let Some(approval_id) = approval_id {
            let approval = load_explicit_approval_in_tx(&mut *conn, owner_id, approval_id)
                .await
                .map_err(|error| match error {
                    GoPolicyError::Db(error) => NamedError::Db(error),
                    _ => NamedError::PolicyDenied("approval_unavailable"),
                })?
                .ok_or(NamedError::PolicyDenied("approval_missing"))?;
            if approval.owner_id != owner_id || !approval_matches_choice(&approval, choice) {
                return Err(NamedError::PolicyDenied("approval_target_mismatch"));
            }
            if persisted {
                let command_id = turn
                    .persisted_command_id
                    .ok_or(NamedError::PolicyDenied("approval_turn_missing"))?;
                if approval.state == "revoked" {
                    return Err(NamedError::PolicyDenied("approval_revoked"));
                }
                if approval.state != "consumed"
                    || approval.consumed_conversation_id != Some(conversation_id)
                    || (approval.consumed_turn_id != Some(command_id)
                        && approval.consumed_start_command_id != Some(command_id))
                {
                    return Err(NamedError::PolicyDenied("approval_turn_mismatch"));
                }
            } else {
                let (Some(requester), Some(operation_key)) = (
                    turn.approval_requester_id,
                    turn.approval_operation_key.as_deref(),
                ) else {
                    return Err(NamedError::PolicyDenied("approval_scope_missing"));
                };
                if requester != approval.requested_by_conversation_id
                    || operation_key != approval.operation_key
                {
                    return Err(NamedError::PolicyDenied("approval_scope_mismatch"));
                }
                let target_ok = if turn.origin == NamedPolicyOrigin::NewChat {
                    approval.target_conversation_id.is_none()
                } else {
                    approval.target_conversation_id == Some(conversation_id)
                };
                if !target_ok {
                    return Err(NamedError::PolicyDenied("approval_target_mismatch"));
                }
                match approval.state.as_str() {
                    "granted" => {}
                    "revoked" => return Err(NamedError::PolicyDenied("approval_revoked")),
                    "pending" => return Err(NamedError::PolicyDenied("approval_pending")),
                    "consumed" => return Err(NamedError::PolicyDenied("approval_consumed")),
                    _ => return Err(NamedError::PolicyDenied("approval_invalid")),
                }
            }
        }
        match actor {
            NamedPolicyActor::Owner => match intent {
                NamedPolicyIntent::Auto => {
                    if approval_id.is_some() {
                        return Err(NamedError::PolicyDenied("approval_auto_not_allowed"));
                    }
                    if !perms.auto_enabled {
                        return Err(NamedError::PolicyDenied("auto_disabled"));
                    }
                }
                NamedPolicyIntent::Explicit => {}
            },
            NamedPolicyActor::Delegate => match intent {
                NamedPolicyIntent::Auto => {
                    if approval_id.is_some() {
                        return Err(NamedError::PolicyDenied("approval_auto_not_allowed"));
                    }
                    if !perms.auto_enabled {
                        return Err(NamedError::PolicyDenied("auto_disabled"));
                    }
                    if !perms.delegates_allowed {
                        return Err(NamedError::PolicyDenied("delegates_disabled"));
                    }
                }
                NamedPolicyIntent::Explicit => {
                    if approval_id.is_none() && !perms.delegates_allowed {
                        return Err(NamedError::PolicyDenied(
                            if !persisted && turn.can_request_approval {
                                "approval_required"
                            } else {
                                "delegates_disabled"
                            },
                        ));
                    }
                }
            },
        }
        Ok(())
    }
}

impl NamedAuthority for PolicyNamedAuthority {
    fn authorize<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        conversation_id: Uuid,
        choice: &'a AuthorizedGoChoice,
    ) -> Pin<Box<dyn Future<Output = Result<(), NamedError>> + Send + 'a>> {
        Box::pin(async move {
            self.authorize_turn_inner(&mut *conn, conversation_id, choice, None)
                .await
        })
    }

    fn authorize_turn<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        conversation_id: Uuid,
        choice: &'a AuthorizedGoChoice,
        turn: Option<&'a NamedTurnContext>,
    ) -> Pin<Box<dyn Future<Output = Result<(), NamedError>> + Send + 'a>> {
        Box::pin(async move {
            self.authorize_turn_inner(&mut *conn, conversation_id, choice, turn)
                .await
        })
    }

    fn resolve_price<'a>(
        &'a self,
        _conn: &'a mut PgConnection,
        owner_id: Uuid,
        model: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<GoPricing, NamedError>> + Send + 'a>> {
        Box::pin(async move {
            if owner_id.is_nil() || model.is_empty() {
                return Err(NamedError::PricingUnavailable);
            }
            Ok(self.price_of(model))
        })
    }
}
