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

/// Эпохи отзыва прав, закреплённые за ожидающей карточкой или очередью.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionPin {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_epoch: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegate_epoch: Option<i64>,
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

pub(crate) async fn load_permission_epochs_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
) -> Result<(i64, i64), sqlx::Error> {
    let row: Option<(i64, i64)> = sqlx::query_as(
        "select auto_epoch, delegate_epoch from go_account_permissions
          where owner_id=$1 and provider=$2 and account=$3",
    )
    .bind(owner_id)
    .bind(GO_PROVIDER)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.unwrap_or((0, 0)))
}

async fn permission_epochs_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: Option<&str>,
) -> Result<(i64, i64), sqlx::Error> {
    if let Some(account) = account {
        return load_permission_epochs_in_tx(&mut *conn, owner_id, account).await;
    }
    let row: Option<(Option<i64>, Option<i64>)> = sqlx::query_as(
        "select sum(auto_epoch)::bigint, sum(delegate_epoch)::bigint
           from go_account_permissions
          where owner_id=$1 and provider=$2",
    )
    .bind(owner_id)
    .bind(GO_PROVIDER)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row
        .map(|(auto, delegates)| (auto.unwrap_or(0), delegates.unwrap_or(0)))
        .unwrap_or((0, 0)))
}

pub(crate) async fn stamp_pinned_permission_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    auto_required: bool,
    delegates_required: bool,
) -> Result<PermissionPin, sqlx::Error> {
    let (auto_epoch, delegate_epoch) =
        load_permission_epochs_in_tx(&mut *conn, owner_id, account).await?;
    Ok(PermissionPin {
        auto_epoch: auto_required.then_some(auto_epoch),
        delegate_epoch: delegates_required.then_some(delegate_epoch),
    })
}

pub(crate) async fn verify_pinned_permission_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    pin: &PermissionPin,
) -> Result<bool, sqlx::Error> {
    if pin.auto_epoch.is_none() && pin.delegate_epoch.is_none() {
        return Ok(true);
    }
    let (auto_epoch, delegate_epoch) =
        load_permission_epochs_in_tx(&mut *conn, owner_id, account).await?;
    Ok(pin.auto_epoch.is_none_or(|value| value == auto_epoch)
        && pin
            .delegate_epoch
            .is_none_or(|value| value == delegate_epoch))
}

pub(crate) async fn pin_schedule_request_permissions_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    request_id: Uuid,
    after: &serde_json::Value,
) -> Result<(), sqlx::Error> {
    let Some(intent) = after.get("go_intent").filter(|value| !value.is_null()) else {
        return Ok(());
    };
    let account = match intent.get("kind").and_then(serde_json::Value::as_str) {
        Some("auto") => None,
        Some("explicit") => match intent.get("account").and_then(serde_json::Value::as_str) {
            Some(account) if valid_account(account) => Some(account.to_owned()),
            _ => return Ok(()),
        },
        _ => return Ok(()),
    };
    let (auto_epoch, delegate_epoch) =
        permission_epochs_in_tx(&mut *conn, owner_id, account.as_deref()).await?;
    let (auto_epoch, delegate_epoch) = if account.is_none() {
        (Some(auto_epoch), Some(delegate_epoch))
    } else {
        (None, Some(delegate_epoch))
    };
    sqlx::query(
        "insert into go_request_permission_pins
           (request_id, owner_id, account, auto_epoch, delegate_epoch)
         values ($1,$2,$3,$4,$5)
         on conflict (request_id) do nothing",
    )
    .bind(request_id)
    .bind(owner_id)
    .bind(account.as_deref())
    .bind(auto_epoch)
    .bind(delegate_epoch)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(crate) async fn request_permission_pin_valid_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    request_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let row: Option<(Option<String>, Option<i64>, Option<i64>)> = sqlx::query_as(
        "select account, auto_epoch, delegate_epoch from go_request_permission_pins
          where request_id=$1 and owner_id=$2",
    )
    .bind(request_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((account, auto_pin, delegate_pin)) = row else {
        return Ok(true);
    };
    if auto_pin.is_none() && delegate_pin.is_none() {
        return Ok(true);
    }
    let (auto_epoch, delegate_epoch) =
        permission_epochs_in_tx(&mut *conn, owner_id, account.as_deref()).await?;
    Ok(auto_pin.is_none_or(|value| value == auto_epoch)
        && delegate_pin.is_none_or(|value| value == delegate_epoch))
}

fn claim_may_be_transmitted(claimed_at: Option<DateTime<Utc>>, delivery_state: &str) -> bool {
    claimed_at.is_some() && matches!(delivery_state, "pending" | "stored_on_machine")
}

async fn command_retired_by_permissions_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<bool, sqlx::Error> {
    type PolicyRow = (Uuid, String, String, String, Option<Uuid>, i64, i64);
    let row: Option<PolicyRow> = sqlx::query_as(
        "select p.owner_id, b.account, p.actor, p.intent, p.approval_id,
                p.auto_epoch, p.delegate_epoch
           from go_command_policies p
           join go_command_bindings b
             on b.command_id=p.command_id and b.conversation_id=p.conversation_id
           join commands c
             on c.id=p.command_id and c.conversation_id=p.conversation_id and c.kind=b.kind
           join conversations conv
             on conv.id=p.conversation_id and conv.owner_id=p.owner_id
           join go_chat_bindings chat
             on chat.conversation_id=p.conversation_id and chat.owner_id=p.owner_id
            and chat.account=b.account
          where p.command_id=$1",
    )
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((owner_id, account, actor, intent, approval_id, stored_auto, stored_delegate)) = row
    else {
        return Ok(false);
    };
    let Some(actor) = NamedPolicyActor::parse(&actor) else {
        return Ok(false);
    };
    let Some(intent) = NamedPolicyIntent::parse(&intent) else {
        return Ok(false);
    };
    let current: Option<(bool, bool, i64, i64)> = sqlx::query_as(
        "select auto_enabled, delegates_allowed, auto_epoch, delegate_epoch
           from go_account_permissions
          where owner_id=$1 and provider=$2 and account=$3",
    )
    .bind(owner_id)
    .bind(GO_PROVIDER)
    .bind(&account)
    .fetch_optional(&mut *conn)
    .await?;
    let (auto_enabled, delegates_allowed, current_auto, current_delegate) =
        current.unwrap_or((false, false, 0, 0));
    match (actor, intent) {
        (NamedPolicyActor::Owner, NamedPolicyIntent::Auto) => {
            Ok(!auto_enabled || current_auto != stored_auto)
        }
        (NamedPolicyActor::Owner, NamedPolicyIntent::Explicit) => Ok(false),
        (NamedPolicyActor::Delegate, NamedPolicyIntent::Auto) => Ok(!auto_enabled
            || !delegates_allowed
            || current_auto != stored_auto
            || current_delegate != stored_delegate),
        (NamedPolicyActor::Delegate, NamedPolicyIntent::Explicit) => {
            if approval_id.is_some() {
                Ok(current_delegate != stored_delegate)
            } else {
                Ok(!delegates_allowed || current_delegate != stored_delegate)
            }
        }
    }
}

async fn steer_blocks_target_retirement_in_tx(
    conn: &mut PgConnection,
    target_command_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(
           select 1 from commands s
            where s.kind='go_steer' and s.target_command_id=$1
              and s.delivery_state <> 'completed'
              and s.dispatch_claimed_at is not null
              and s.delivery_state in ('pending','stored_on_machine'))",
    )
    .bind(target_command_id)
    .fetch_one(&mut *conn)
    .await
}

/// Гасит одну отозванную неисполненную команду под уже взятыми замками пары,
/// очереди и строки команды. Возможная передача не отменяется; ошибки не
/// маскируются завершением в обход квитанции.
async fn settle_one_retired_command_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<bool, sqlx::Error> {
    type Row = (
        String,
        String,
        Option<DateTime<Utc>>,
        i32,
        Uuid,
        Uuid,
        Option<Uuid>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = sqlx::query_as(
        "select c.kind, c.delivery_state, c.dispatch_claimed_at, c.dispatch_attempt,
                conv.owner_id, c.machine_id,
                (select i.id from inputs i where i.command_id=c.id),
                (select i.state from inputs i where i.command_id=c.id),
                (select e.state from executions e where e.id=c.execution_id)
           from commands c
           join conversations conv on conv.id=c.conversation_id
          where c.id=$1
            for update of c",
    )
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((
        kind,
        delivery_state,
        claimed_at,
        attempt,
        owner_id,
        machine_id,
        input_id,
        input_state,
        execution_state,
    )) = row
    else {
        return Ok(false);
    };
    if !matches!(kind.as_str(), "go_start" | "go_input" | "go_steer")
        || delivery_state == "completed"
        || claim_may_be_transmitted(claimed_at, &delivery_state)
    {
        return Ok(false);
    }
    if !command_retired_by_permissions_in_tx(&mut *conn, command_id).await? {
        return Ok(false);
    }
    match kind.as_str() {
        "go_start" => {
            if execution_state.as_deref() != Some("created") {
                return Ok(false);
            }
            crate::ingest::apply_command_rejected_in_tx(
                &mut *conn,
                machine_id,
                command_id,
                attempt,
                "policy_revoked",
                Uuid::now_v7(),
            )
            .await
            .map_err(|error| match error {
                crate::ingest::IngestError::Database => {
                    sqlx::Error::Protocol("reject start database".into())
                }
                other => sqlx::Error::Protocol(format!("reject start: {other}")),
            })?;
            Ok(true)
        }
        "go_steer" => {
            let applied = crate::delivery::receipts::apply_input_receipt_in_tx(
                &mut *conn,
                command_id,
                attempt,
                crate::delivery::receipts::InputReceipt::ExplicitRejection {
                    reason: "policy_revoked".into(),
                },
                Uuid::now_v7(),
            )
            .await?;
            Ok(matches!(
                applied,
                crate::delivery::receipts::ApplyOutcome::Applied { .. }
            ))
        }
        "go_input" => match input_state.as_deref() {
            Some("queued") => {
                if steer_blocks_target_retirement_in_tx(&mut *conn, command_id).await? {
                    return Ok(false);
                }
                crate::go_named::cancel_named_turn_for_command_in_tx(&mut *conn, command_id)
                    .await?;
                let running: bool = sqlx::query_scalar(
                    "select exists(select 1 from executions
                      where conversation_id=(select conversation_id from commands where id=$1)
                        and state='running')",
                )
                .bind(command_id)
                .fetch_one(&mut *conn)
                .await?;
                if !running && let Some(input_id) = input_id {
                    let conversation_id: Uuid =
                        sqlx::query_scalar("select conversation_id from commands where id=$1")
                            .bind(command_id)
                            .fetch_one(&mut *conn)
                            .await?;
                    crate::go_named::reject_queued_named_in_tx(
                        &mut *conn,
                        owner_id,
                        conversation_id,
                        input_id,
                        command_id,
                        "policy_revoked",
                        Uuid::now_v7(),
                    )
                    .await?;
                }
                Ok(true)
            }
            Some("dispatched") => {
                if steer_blocks_target_retirement_in_tx(&mut *conn, command_id).await? {
                    return Ok(false);
                }
                let applied = crate::delivery::receipts::apply_input_receipt_in_tx(
                    &mut *conn,
                    command_id,
                    attempt,
                    crate::delivery::receipts::InputReceipt::RejectedBeforeTransmission {
                        reason: "policy_revoked".into(),
                    },
                    Uuid::now_v7(),
                )
                .await?;
                Ok(matches!(
                    applied,
                    crate::delivery::receipts::ApplyOutcome::Applied { .. }
                ))
            }
            _ => Ok(false),
        },
        _ => Ok(false),
    }
}

/// Вызывается выдачей до проверки привязки для освобождённого захвата:
/// только точный отзыв прав гасит неисполненную команду, возможная передача
/// остаётся нетронутой.
pub(crate) async fn settle_released_retired_command_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<bool, sqlx::Error> {
    if !settle_one_retired_command_in_tx(&mut *conn, command_id).await? {
        return Ok(false);
    }
    let target: Option<Uuid> = sqlx::query_scalar(
        "select target_command_id from commands where id=$1 and kind='go_steer'",
    )
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    if let Some(target) = target {
        let _ = settle_one_retired_command_in_tx(&mut *conn, target).await?;
    }
    Ok(true)
}

#[derive(Clone, Debug)]
pub(crate) struct UnissuedPermissionCommand {
    pub(crate) command_id: Uuid,
    pub(crate) conversation_id: Uuid,
    pub(crate) kind: String,
    pub(crate) delivery_state: String,
    pub(crate) claimed: bool,
    pub(crate) intent: String,
    pub(crate) actor: String,
    pub(crate) approval_id: Option<Uuid>,
    pub(crate) auto_epoch: i64,
    pub(crate) delegate_epoch: i64,
    pub(crate) machine_id: Uuid,
    pub(crate) harness: String,
    pub(crate) profile_id: Uuid,
    pub(crate) binding_revision: Uuid,
    pub(crate) account_revision: i64,
    pub(crate) catalog_generation: i64,
}

type UnissuedPermissionRow = (
    Uuid,
    Uuid,
    String,
    String,
    bool,
    String,
    String,
    Option<Uuid>,
    i64,
    i64,
    Uuid,
    String,
    Uuid,
    Uuid,
    i64,
    i64,
);

pub(crate) async fn unissued_permission_commands_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    revoke_auto: bool,
    revoke_delegates: bool,
    limit: Option<i64>,
) -> Result<Vec<UnissuedPermissionCommand>, sqlx::Error> {
    if !revoke_auto && !revoke_delegates {
        return Ok(Vec::new());
    }
    let rows: Vec<UnissuedPermissionRow> = sqlx::query_as(
        "select c.id, c.conversation_id, c.kind, c.delivery_state,
                c.dispatch_claimed_at is not null,
                p.intent, p.actor, p.approval_id, p.auto_epoch, p.delegate_epoch,
                b.machine_id, b.harness, b.profile_id, b.binding_revision,
                b.account_revision, b.catalog_generation
           from commands c
           join go_command_policies p on p.command_id=c.id
           join go_command_bindings b on b.command_id=c.id
          where p.owner_id=$1 and b.account=$2
            and c.kind in ('go_start','go_input','go_steer')
            and c.delivery_state <> 'completed'
            and not (c.dispatch_claimed_at is not null
                     and c.delivery_state in ('pending','stored_on_machine'))
            and (($3 and p.intent='auto') or ($4 and p.actor='delegate'))
          order by c.conversation_id,
                   case c.kind when 'go_steer' then 0 when 'go_input' then 1 else 2 end,
                   c.id
          limit $5",
    )
    .bind(owner_id)
    .bind(account)
    .bind(revoke_auto)
    .bind(revoke_delegates)
    .bind(limit.unwrap_or(i64::MAX))
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                command_id,
                conversation_id,
                kind,
                delivery_state,
                claimed,
                intent,
                actor,
                approval_id,
                auto_epoch,
                delegate_epoch,
                machine_id,
                harness,
                profile_id,
                binding_revision,
                account_revision,
                catalog_generation,
            )| UnissuedPermissionCommand {
                command_id,
                conversation_id,
                kind,
                delivery_state,
                claimed,
                intent,
                actor,
                approval_id,
                auto_epoch,
                delegate_epoch,
                machine_id,
                harness,
                profile_id,
                binding_revision,
                account_revision,
                catalog_generation,
            },
        )
        .collect())
}

async fn invalidate_unissued_operations_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    revoke_auto: bool,
    revoke_delegates: bool,
) -> Result<(), sqlx::Error> {
    if !revoke_auto && !revoke_delegates {
        return Ok(());
    }
    crate::go_usage::lock_poll_pair_in_tx(&mut *conn, owner_id, account).await?;
    let candidates = unissued_permission_commands_in_tx(
        &mut *conn,
        owner_id,
        account,
        revoke_auto,
        revoke_delegates,
        None,
    )
    .await?;
    let mut by_conversation: std::collections::BTreeMap<Uuid, Vec<Uuid>> =
        std::collections::BTreeMap::new();
    for candidate in candidates {
        by_conversation
            .entry(candidate.conversation_id)
            .or_default()
            .push(candidate.command_id);
    }
    for (conversation_id, commands) in by_conversation {
        let queue_locked = sqlx::query_scalar::<_, Uuid>(
            "select conversation_id from queue_state where conversation_id=$1 for update",
        )
        .bind(conversation_id)
        .fetch_optional(&mut *conn)
        .await?
        .is_some();
        if !queue_locked {
            continue;
        }
        for command_id in commands {
            let _ = settle_one_retired_command_in_tx(&mut *conn, command_id).await?;
        }
    }
    Ok(())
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
    type ExistingPermission = (i64, bool, bool, i64, i64);
    let existing: Option<ExistingPermission> = sqlx::query_as(
        "select revision, auto_enabled, delegates_allowed, auto_epoch, delegate_epoch
           from go_account_permissions
          where owner_id=$1 and provider=$2 and account=$3 for update",
    )
    .bind(owner_id)
    .bind(GO_PROVIDER)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    let (current, previous_auto, previous_delegates, previous_auto_epoch, previous_delegate_epoch) =
        existing.unwrap_or((0, false, false, 0, 0));
    if base_revision != current {
        return Err(GoPolicyError::Conflict(current));
    }
    let revoke_auto = previous_auto && !auto_enabled;
    let revoke_delegates = previous_delegates && !delegates_allowed;
    let auto_epoch = previous_auto_epoch + if revoke_auto { 1 } else { 0 };
    let delegate_epoch = previous_delegate_epoch + if revoke_delegates { 1 } else { 0 };
    let revision = if existing.is_some() {
        sqlx::query_scalar(
            "update go_account_permissions
                set auto_enabled=$4, delegates_allowed=$5, revision=revision+1,
                    updated_at=$6, auto_epoch=$7, delegate_epoch=$8
              where owner_id=$1 and provider=$2 and account=$3
              returning revision",
        )
        .bind(owner_id)
        .bind(GO_PROVIDER)
        .bind(account)
        .bind(auto_enabled)
        .bind(delegates_allowed)
        .bind(now)
        .bind(auto_epoch)
        .bind(delegate_epoch)
        .fetch_one(&mut *conn)
        .await?
    } else {
        sqlx::query_scalar(
            "insert into go_account_permissions
               (owner_id, provider, account, auto_enabled, delegates_allowed, revision,
                updated_at, auto_epoch, delegate_epoch)
             values ($1,$2,$3,$4,$5,1,$6,$7,$8)
             returning revision",
        )
        .bind(owner_id)
        .bind(GO_PROVIDER)
        .bind(account)
        .bind(auto_enabled)
        .bind(delegates_allowed)
        .bind(now)
        .bind(auto_epoch)
        .bind(delegate_epoch)
        .fetch_one(&mut *conn)
        .await?
    };
    if revoke_delegates {
        revoke_explicit_approvals_in_tx(&mut *conn, owner_id, account, now).await?;
    }
    invalidate_unissued_operations_in_tx(
        &mut *conn,
        owner_id,
        account,
        revoke_auto,
        revoke_delegates,
    )
    .await?;
    Ok(AccountPermissionView {
        auto_enabled,
        delegates_allowed,
        revision,
    })
}

async fn revoke_explicit_approvals_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update go_explicit_approvals
            set state='revoked', decided_at=coalesce(decided_at,$3), updated_at=$3
          where owner_id=$1 and account=$2 and state in ('pending','granted')",
    )
    .bind(owner_id)
    .bind(account)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Под замками владельца и пары отделяет права прежнего профиля. Даже
/// выключенный флаг может иметь старые запросы или разовые одобрения.
pub(crate) async fn retire_replaced_profile_permissions_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into go_account_permissions
           (owner_id, provider, account, updated_at, auto_epoch, delegate_epoch)
         values ($1,$2,$3,$4,1,1)
         on conflict (owner_id, provider, account) do update
            set auto_enabled=false, delegates_allowed=false,
                revision=go_account_permissions.revision+1, updated_at=excluded.updated_at,
                auto_epoch=go_account_permissions.auto_epoch+1,
                delegate_epoch=go_account_permissions.delegate_epoch+1",
    )
    .bind(owner_id)
    .bind(GO_PROVIDER)
    .bind(account)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    revoke_explicit_approvals_in_tx(&mut *conn, owner_id, account, now).await?;
    invalidate_unissued_operations_in_tx(&mut *conn, owner_id, account, true, true).await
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
    let (auto_epoch, delegate_epoch) =
        load_permission_epochs_in_tx(&mut *conn, owner_id, &choice.account).await?;
    sqlx::query(
        "insert into go_command_policies
           (command_id, owner_id, conversation_id, actor, origin, intent, approval_id,
            auto_epoch, delegate_epoch)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
    )
    .bind(command_id)
    .bind(owner_id)
    .bind(conversation_id)
    .bind(turn.actor.as_str())
    .bind(turn.origin.as_str())
    .bind(turn.intent.as_str())
    .bind(turn.approval_id)
    .bind(auto_epoch)
    .bind(delegate_epoch)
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
        let mut persisted_epochs: Option<(i64, i64)> = None;
        let mut possibly_transmitted = false;
        let (owner_id, actor, intent, approval_id, persisted) = if let Some(command_id) =
            turn.persisted_command_id
        {
            if turn.accepted_command_id.is_some() {
                return Err(NamedError::PolicyDenied("command_policy_mismatch"));
            }
            type PolicyRow = (
                Uuid,
                Uuid,
                String,
                String,
                String,
                Option<Uuid>,
                i64,
                i64,
                bool,
            );
            let row: Option<PolicyRow> = sqlx::query_as(
                "select p.owner_id, p.conversation_id, p.actor, p.origin, p.intent,
                        p.approval_id, p.auto_epoch, p.delegate_epoch,
                        (c.dispatch_claimed_at is not null
                         and c.delivery_state in ('pending','stored_on_machine'))
                   from go_command_policies p
                   join commands c on c.id=p.command_id
                  where p.command_id=$1",
            )
            .bind(command_id)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((
                owner_id,
                policy_conversation,
                actor,
                origin,
                intent,
                approval_id,
                auto_epoch,
                delegate_epoch,
                claimed,
            )) = row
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
            persisted_epochs = Some((auto_epoch, delegate_epoch));
            possibly_transmitted = claimed;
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
        let (current_auto_epoch, current_delegate_epoch) =
            load_permission_epochs_in_tx(&mut *conn, owner_id, &choice.account)
                .await
                .map_err(NamedError::Db)?;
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
        if persisted && possibly_transmitted {
            return Ok(());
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
                    if let Some((auto_epoch, _)) = persisted_epochs
                        && auto_epoch != current_auto_epoch
                    {
                        return Err(NamedError::PolicyDenied("auto_revoked"));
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
                    if let Some((auto_epoch, delegate_epoch)) = persisted_epochs {
                        if auto_epoch != current_auto_epoch {
                            return Err(NamedError::PolicyDenied("auto_revoked"));
                        }
                        if delegate_epoch != current_delegate_epoch {
                            return Err(NamedError::PolicyDenied("delegates_revoked"));
                        }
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
                    if persisted_epochs
                        .is_some_and(|(_, delegate_epoch)| delegate_epoch != current_delegate_epoch)
                    {
                        return Err(NamedError::PolicyDenied("delegates_revoked"));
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
