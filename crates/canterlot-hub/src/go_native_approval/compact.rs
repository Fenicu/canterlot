use std::time::Duration;

use canterlot_proto::{
    go_native_execution::valid_native_fixed_operation,
    worker::v1::{Command, CompactSession, GoNativeCompact, command::Kind},
};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use tokio::time::Instant;
use uuid::Uuid;

use super::{
    ApprovalError, ExecutionControl, Scope,
    authority::OperationAuthority,
    journal,
    lifecycle::{load_start_launch_in_tx, start_binding},
    reservation::{
        self, OperationKey, ReservationError,
        issuance::{
            ReservedPrice, TransferIntentResult, check_reserved_eligibility_in_tx,
            record_transfer_intent_in_tx,
        },
    },
};
use crate::{
    config::LimitsConfig,
    delivery::{
        LockedQueue,
        control::{self, CompactOutcome, ControlError},
    },
    http::AppState,
    model::RunSlot,
    session::{NativeCommandScope, Registry},
};

pub(crate) mod settlement;
mod unsent;

pub(crate) use unsent::settle_refusal;

const REFUSED: ControlError = ControlError::InvalidRequest {
    reason: "go_policy_refused",
};
const BUSY: ControlError = ControlError::InvalidRequest {
    reason: "run_in_progress",
};
const COMPACT_TIMEOUT: Duration = Duration::from_millis(1200);

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Handoff {
    control: ExecutionControl,
    data_key: Uuid,
    conversation: Uuid,
    operation: Uuid,
    issuance: Uuid,
    start: Uuid,
    correlation: Uuid,
}

impl Handoff {
    pub(crate) fn scope(&self) -> NativeCommandScope {
        self.control.command_scope()
    }

    pub(crate) fn data_key(&self) -> Uuid {
        self.data_key
    }

    fn key<'a>(&self, command: &'a Command) -> OperationKey<'a> {
        OperationKey {
            conversation: self.conversation,
            operation_id: self.operation,
            command,
        }
    }
}

#[derive(sqlx::FromRow)]
struct Target {
    machine: Uuid,
    execution: Uuid,
    generation: i64,
    connection: Option<Uuid>,
    incarnation: Option<Uuid>,
}

async fn target(
    conn: &mut PgConnection,
    owner: Uuid,
    conversation: Uuid,
    restore: Uuid,
) -> Result<Option<Target>, sqlx::Error> {
    sqlx::query_as(
        "select c.machine_id as machine,e.id as execution,e.generation,
                i.connection_id as connection,i.control_incarnation as incarnation
           from conversations c join executions e on e.conversation_id=c.id
           left join go_native_reservations s on s.execution_id=e.id and s.start_anchor
           left join go_native_transfer_intents i on i.command_id=s.command_id
               and i.restore_generation=$3
          where c.id=$1 and c.owner_id=$2 and c.trashed_at is null
            and e.state not in ('stopped','failed') and go_native_execution_pinned(e.id)",
    )
    .bind(conversation)
    .bind(owner)
    .bind(restore)
    .fetch_optional(conn)
    .await
}

pub(crate) async fn request(
    app: &AppState,
    owner: Uuid,
    conversation: Uuid,
    key: &str,
    correlation: Uuid,
) -> Result<CompactOutcome, ControlError> {
    if !app.release.go_native_execution() {
        return control::request_compaction(&app.pool, owner, conversation, key, correlation).await;
    }
    crate::idempotency::validate_key(key)
        .map_err(|reason| ControlError::InvalidRequest { reason })?;
    let Some(target) = target(
        &mut *app.pool.acquire().await?,
        owner,
        conversation,
        app.installation.restore_generation,
    )
    .await?
    else {
        return control::request_compaction(&app.pool, owner, conversation, key, correlation).await;
    };
    let pool = app.pool.clone();
    let registry = app.registry.clone();
    let limits = app.limits.clone();
    let restore = app.installation.restore_generation;
    let key = key.to_owned();
    // Отмена HTTP после commit не должна потерять единственный билет выдачи.
    tokio::spawn(async move {
        let req = Request {
            owner,
            conversation,
            key,
            correlation,
            restore,
        };
        let (receipt, ticket) = reserve(&pool, &registry, &limits, req, target).await?;
        if let Some((handoff, command)) = ticket
            && let Err((error, handoff)) = registry.enqueue_native_compact(handoff, &command)
        {
            tracing::warn!(correlation_id = %correlation, %error, "native compact enqueue failed");
            settle_refusal(&pool, *handoff, &command).await;
        }
        Ok(receipt)
    })
    .await
    .map_err(|error| sqlx::Error::Protocol(error.to_string()))?
}

struct Request {
    owner: Uuid,
    conversation: Uuid,
    key: String,
    correlation: Uuid,
    restore: Uuid,
}

async fn reserve(
    pool: &PgPool,
    registry: &Registry,
    limits: &LimitsConfig,
    req: Request,
    target: Target,
) -> Result<(CompactOutcome, Option<(Handoff, Command)>), ControlError> {
    let control = target.connection.and_then(|connection| {
        ExecutionControl::capture(
            registry,
            Scope {
                owner: req.owner,
                machine: target.machine,
                control: connection,
                restore: req.restore,
            },
        )
        .filter(|control| Some(control.incarnation()) == target.incarnation)
    });
    let original_data =
        control.and_then(|control| registry.native_compact_data(control.command_scope()));
    let mut tx = crate::db::begin(pool).await?;
    crate::conversations::lock_owner(&mut tx, req.owner).await?;
    let hash = control::compact_hash(req.conversation);
    if let Some(outcome) = control::lookup(
        &mut tx,
        req.owner,
        &req.key,
        control::COMPACT_OPERATION,
        &hash,
    )
    .await?
    {
        return Ok((outcome, None));
    }
    let control = control.ok_or(REFUSED)?;
    let data_key = original_data.ok_or(REFUSED)?;
    let start = established(
        &mut tx,
        registry,
        control,
        req.conversation,
        target.execution,
        limits,
    )
    .await?
    .ok_or(REFUSED)?;
    let binding = start_binding(&start).ok_or(REFUSED)?;
    let generation = u64::try_from(target.generation).map_err(|_| REFUSED)?;
    let mut queue = lock_target(
        &mut tx,
        control,
        req.conversation,
        target.execution,
        generation,
        None,
    )
    .await?;
    let command_id = Uuid::now_v7();
    let command = Command {
        command_id: command_id.to_string(),
        execution_id: target.execution.to_string(),
        execution_generation: generation,
        dispatch_attempt: 1,
        kind: Some(Kind::GoNativeCompact(GoNativeCompact {
            binding: Some(binding),
            compact: Some(CompactSession {}),
        })),
    };
    let handoff = Handoff {
        control,
        data_key,
        conversation: req.conversation,
        operation: Uuid::now_v7(),
        issuance: Uuid::now_v7(),
        start: start.command_id.parse().map_err(|_| REFUSED)?,
        correlation: req.correlation,
    };
    let key = handoff.key(&command);
    reservation::reserve_in_tx(
        &mut tx,
        registry,
        control,
        key,
        OperationAuthority::DirectOwner { owner: req.owner },
        limits,
    )
    .await
    .map_err(reservation_error)?
    .ok_or(REFUSED)?;
    let recorded =
        record_transfer_intent_in_tx(&mut tx, registry, control, key, handoff.issuance, limits)
            .await
            .map_err(approval_error)?;
    if recorded != Some(TransferIntentResult::Recorded)
        || !protect_start(&mut tx, handoff.start).await?
        || registry.native_compact_data(handoff.scope()) != Some(data_key)
    {
        return Err(REFUSED);
    }
    control::mark_compaction_requested(&mut queue);
    queue
        .save(
            &mut tx,
            &RunSlot::Free,
            Some(target.execution),
            req.correlation,
        )
        .await?;
    let receipt = CompactOutcome::Requested { command_id };
    control::record(
        &mut tx,
        req.owner,
        &req.key,
        control::COMPACT_OPERATION,
        &hash,
        req.conversation,
        &receipt,
    )
    .await?;
    tx.commit().await?;
    Ok((receipt, Some((handoff, command))))
}

async fn established(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    conversation: Uuid,
    execution: Uuid,
    limits: &LimitsConfig,
) -> Result<Option<Command>, sqlx::Error> {
    let scope = control.scope();
    let Some((operation, command)) =
        load_start_launch_in_tx(tx, scope.owner, scope.machine, conversation, execution).await?
    else {
        return Ok(None);
    };
    let original: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_transfer_intents
          where command_id::text=$1 and connection_id=$2 and control_incarnation=$3
            and restore_generation=$4)",
    )
    .bind(&command.command_id)
    .bind(scope.control)
    .bind(control.incarnation())
    .bind(scope.restore)
    .fetch_one(&mut **tx)
    .await?;
    if !original
        || !journal::established_in_tx(
            tx,
            registry,
            control,
            OperationKey {
                conversation,
                operation_id: operation,
                command: &command,
            },
            limits,
        )
        .await
        .map_err(|ApprovalError::Db(error)| error)?
    {
        return Ok(None);
    }
    Ok(Some(command))
}

async fn protect_start(conn: &mut PgConnection, start: Uuid) -> Result<bool, sqlx::Error> {
    Ok(journal::protect_launch_journals(conn, start).await?
        && journal::protect_start_disputes(conn, start).await?)
}

pub(super) async fn in_flight(
    conn: &mut PgConnection,
    execution: Uuid,
    except: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from go_native_reservations r
            join commands c on c.id=r.command_id and c.kind='go_native_compact'
            join quota_turn_assignments a on a.turn_id=r.command_id
           where r.execution_id=$1 and r.command_id is distinct from $2
             and a.state in ('assigned','active','uncertain'))",
    )
    .bind(execution)
    .bind(except)
    .fetch_one(conn)
    .await
}

async fn lock_target(
    tx: &mut Transaction<'_, Postgres>,
    control: ExecutionControl,
    conversation: Uuid,
    execution: Uuid,
    generation: u64,
    except: Option<Uuid>,
) -> Result<LockedQueue, ControlError> {
    let queue = control::lock_conversation(tx, control.scope().owner, conversation).await?;
    control::refuse_guarded(tx, conversation).await?;
    control::check_compact_rewind(tx, conversation).await?;
    if queue.slot()? != RunSlot::Free || in_flight(tx, execution, except).await? {
        return Err(BUSY);
    }
    // До материализации первого ввода у задания делегата ещё нет назначения.
    // Сжатие в этом промежутке помешало бы выдать уже сохранённое задание.
    let valid: bool = sqlx::query_scalar(
        "select exists(
            select 1 from executions e join conversations c on c.id=e.conversation_id
             where e.id=$1 and c.id=$2 and e.generation=$3 and c.owner_id=$4
               and c.machine_id=$5 and c.trashed_at is null and c.pending_settings='{}'::jsonb
               and e.state='running' and e.outcome is null and e.retired_reason is null
               and not e.owner_stop_requested and not e.hibernate_requested and not e.fresh_fork
          ) and not exists(
            select 1 from go_native_reservations r
             join commands c on c.id=r.command_id and c.kind='go_native_input'
             join quota_turn_assignments a on a.turn_id=r.command_id
            where r.execution_id=$1 and a.state in ('assigned','active','uncertain')
          ) and not exists(
            select 1 from go_native_delegate_tasks where conversation_id=$2 and state='pending'
          )",
    )
    .bind(execution)
    .bind(conversation)
    .bind(i64::try_from(generation).map_err(|_| REFUSED)?)
    .bind(control.scope().owner)
    .bind(control.scope().machine)
    .fetch_one(&mut **tx)
    .await?;
    if queue.closed || !valid {
        return Err(REFUSED);
    }
    let open: i64 = sqlx::query_scalar(crate::requests::LIVE_OPEN_REQUESTS)
        .bind(conversation)
        .fetch_one(&mut **tx)
        .await?;
    if open != 0 {
        return Err(BUSY);
    }
    Ok(queue)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DequeueDecision {
    Authorized,
    Refused,
    Uncertain,
}

pub(crate) async fn authorize_dequeue(
    pool: &PgPool,
    registry: &Registry,
    handoff: &Handoff,
    command: &Command,
    limits: &LimitsConfig,
) -> DequeueDecision {
    let scope = handoff.scope();
    if registry.native_compact_data(scope) != Some(handoff.data_key) {
        return DequeueDecision::Uncertain;
    }
    let allowed = tokio::time::timeout(
        COMPACT_TIMEOUT,
        authorize_in_transaction(pool, registry, handoff, command, limits),
    )
    .await;
    if registry.native_compact_data(scope) != Some(handoff.data_key) {
        return DequeueDecision::Uncertain;
    }
    match allowed {
        Ok(Ok(deadline)) if Instant::now() < deadline => DequeueDecision::Authorized,
        Ok(Err(ControlError::InvalidRequest { .. } | ControlError::GuardedCopy)) => {
            DequeueDecision::Refused
        }
        _ => DequeueDecision::Uncertain,
    }
}

async fn authorize_in_transaction(
    pool: &PgPool,
    registry: &Registry,
    handoff: &Handoff,
    command: &Command,
    limits: &LimitsConfig,
) -> Result<Instant, ControlError> {
    let Some(Kind::GoNativeCompact(body)) = &command.kind else {
        return Err(REFUSED);
    };
    let execution = command.execution_id.parse().map_err(|_| REFUSED)?;
    let command_id = command.command_id.parse::<Uuid>().map_err(|_| REFUSED)?;
    let deadline = Instant::now() + COMPACT_TIMEOUT;
    let mut tx = crate::db::begin(pool).await?;
    sqlx::query("set local lock_timeout = '300ms'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("set local statement_timeout = '800ms'")
        .execute(&mut *tx)
        .await?;
    let start = established(
        &mut tx,
        registry,
        handoff.control,
        handoff.conversation,
        execution,
        limits,
    )
    .await?
    .ok_or(REFUSED)?;
    if start.command_id.parse::<Uuid>().ok() != Some(handoff.start)
        || !start_binding(&start)
            .zip(body.binding.as_ref())
            .is_some_and(|(anchor, binding)| valid_native_fixed_operation(&anchor, binding))
    {
        return Err(REFUSED);
    }
    lock_target(
        &mut tx,
        handoff.control,
        handoff.conversation,
        execution,
        command.execution_generation,
        Some(command_id),
    )
    .await?;
    let scope = handoff.scope();
    let exact: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_transfer_intents i
           join go_native_reservations r on r.command_id=i.command_id
           join commands c on c.id=i.command_id
          where i.command_id=$1 and i.issuance_id=$2 and i.connection_id=$3
            and i.control_incarnation=$4 and i.report_generation=$5::text::numeric
            and i.restore_generation=$6 and i.dispatch_attempt=1 and r.authority_actor='owner'
            and not exists(select 1 from go_native_input_facts f where f.command_id=i.command_id)
            and not exists(select 1 from go_native_journal_facts f where f.command_id=i.command_id))",
    )
    .bind(command_id)
    .bind(handoff.issuance)
    .bind(scope.connection)
    .bind(scope.incarnation)
    .bind(scope.report_generation.to_string())
    .bind(scope.restore)
    .fetch_one(&mut *tx)
    .await?;
    if !exact || !protect_start(&mut tx, handoff.start).await? {
        return Err(REFUSED);
    }
    // Состояние очереди и доказательство удерживаются до окончательного
    // решения. После commit только единственный читатель может выдать кадр.
    let eligibility = check_reserved_eligibility_in_tx(
        &mut tx,
        registry,
        handoff.control,
        handoff.key(command),
        limits,
    )
    .await
    .map_err(approval_error)?
    .filter(|eligibility| eligibility.scope == scope)
    .ok_or(REFUSED)?;
    let deadline = match eligibility.price {
        ReservedPrice::Free => deadline,
        ReservedPrice::Paid(paid) => deadline.min(paid.deadline(&mut tx).await?.ok_or(REFUSED)?),
    };
    if deadline <= Instant::now() || registry.native_compact_data(scope) != Some(handoff.data_key) {
        return Err(REFUSED);
    }
    tx.commit().await?;
    Ok(deadline)
}

fn approval_error(ApprovalError::Db(error): ApprovalError) -> ControlError {
    error.into()
}

fn reservation_error(error: ReservationError) -> ControlError {
    match error {
        ReservationError::Proof(error) => approval_error(error),
        ReservationError::Assignment(crate::quota_turns::TurnAssignmentError::Db(error))
        | ReservationError::Db(error) => error.into(),
        ReservationError::Assignment(_) => REFUSED,
    }
}
