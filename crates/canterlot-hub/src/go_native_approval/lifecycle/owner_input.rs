use std::{sync::Arc, time::Duration};

use canterlot_proto::release::ReleaseGates;
use sqlx::PgPool;
use tokio::{sync::oneshot, time::Instant};
use tokio_util::sync::CancellationToken;

use super::{
    grant::{NativeInputGrantBinding, load_persisted_input_probe_binding_in_tx},
    *,
};
use crate::{
    conversations::{self, SubmitMessage},
    go_intent::{GoIntentInput, GoIntentKind},
    go_native_approval::{Scope, reservation::ReservationError},
    go_owner::OwnerChatError,
    session::native_readiness::{NativeGrantError, ProbeEnded},
};

pub(crate) struct Context {
    pub pool: PgPool,
    pub registry: Registry,
    pub limits: Arc<LimitsConfig>,
    pub release: ReleaseGates,
    pub restore: Uuid,
    pub shutdown: CancellationToken,
}

pub(super) struct Handoff {
    pub(super) control: ExecutionControl,
    pub(super) data_key: Uuid,
    pub(super) binding: NativeInputGrantBinding,
    pub(super) deadline: Instant,
}

pub(super) enum HandoffError {
    RefusedBeforeIssue,
    Unconfirmed,
}

impl Handoff {
    pub(super) async fn deliver(&self, context: &Context) -> Result<(), HandoffError> {
        let pending = context
            .registry
            .start_fixed_input_probe(
                context.release,
                self.binding.clone(),
                self.data_key,
                self.deadline,
            )
            .map_err(|_| HandoffError::Unconfirmed)?;
        let ready = pending.wait().await.map_err(|end| match end {
            ProbeEnded::Busy | ProbeEnded::Stale => HandoffError::RefusedBeforeIssue,
            ProbeEnded::Deadline | ProbeEnded::Invalidated => HandoffError::Unconfirmed,
        })?;
        let grant = ready
            .issue(&context.pool, self.control, &context.limits)
            .await
            .map_err(|error| match error {
                NativeGrantError::Refused => HandoffError::RefusedBeforeIssue,
                _ => HandoffError::Unconfirmed,
            })?;
        grant
            .enqueue(&context.pool, self.control, &context.limits)
            .await
            .map_err(|_| HandoffError::Unconfirmed)
    }
}

pub(crate) async fn submit(
    context: Context,
    req: SubmitMessage,
    correlation: Uuid,
    device: Option<String>,
    intent: Option<GoIntentInput>,
) -> Result<SubmittedInput, OwnerChatError> {
    if !context.release.go_native_execution() || context.shutdown.is_cancelled() {
        return Err(OwnerChatError::CapabilityMissing);
    }
    let (respond, response) = oneshot::channel();
    // Отмена HTTP не отбирает единственное право на выдачу после commit.
    tokio::spawn(async move {
        let handoff = match accept(
            &context,
            &req,
            correlation,
            device.as_deref(),
            intent.as_ref(),
        )
        .await
        {
            Ok((submitted, handoff)) => {
                let _ = respond.send(Ok(submitted));
                handoff
            }
            Err(error) => {
                let _ = respond.send(Err(error));
                return;
            }
        };
        if let Some(handoff) = handoff {
            let delivered = tokio::select! {
                _ = context.shutdown.cancelled() => false,
                result = tokio::time::timeout(Duration::from_secs(30), handoff.deliver(&context)) =>
                    result.is_ok_and(|result| result.is_ok()),
            };
            if !delivered {
                // Сохраняем очередь и исходное намерение, если оно уже появилось.
                tracing::warn!(correlation_id = %correlation, "native owner input handoff ended without a confirmed enqueue");
            }
        }
    });
    response
        .await
        .map_err(|_| sqlx::Error::Protocol("native owner input task ended".into()))?
}

#[derive(sqlx::FromRow)]
struct StartLink {
    execution_id: Uuid,
    execution_generation: i64,
    connection_id: Uuid,
    control_incarnation: Uuid,
}

const REFUSED: OwnerChatError = OwnerChatError::InvalidState("go_policy_refused");

async fn accept(
    context: &Context,
    req: &SubmitMessage,
    correlation: Uuid,
    device: Option<&str>,
    intent: Option<&GoIntentInput>,
) -> Result<(SubmittedInput, Option<Handoff>), OwnerChatError> {
    let owner = req.owner_id;
    let conversation = req.conversation_id;
    let hash = idempotency::request_hash(
        OPERATION,
        &json!({
            "owner_native_submit": 1,
            "conversation_id": conversation,
            "content": req.content,
            "attachment_ids": req.attachment_ids,
            "retry_of": req.retry_of,
            "go_intent": intent,
        }),
    );
    let mut tx = crate::db::begin(&context.pool).await?;
    conversations::lock_owner(&mut tx, owner).await?;
    let (machine, closed, busy): (Uuid, Option<bool>, Option<bool>) = sqlx::query_as(
        "select c.machine_id,q.closed,q.run_slot<>'free' from conversations c
           left join queue_state q on q.conversation_id=c.id
          where c.id=$1 and c.owner_id=$2 and c.trashed_at is null",
    )
    .bind(conversation)
    .bind(owner)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(OwnerChatError::NotFound)?;
    if let Some(submitted) = replay(&mut tx, req, &hash).await? {
        tx.rollback().await?;
        return Ok((submitted, None));
    }
    if closed == Some(true) {
        return Err(SubmitError::ConversationClosed.into());
    }
    if !req.attachment_ids.is_empty() {
        return Err(OwnerChatError::AttachmentUnsupported);
    }
    if req.retry_of.is_some() {
        return Err(SubmitError::InvalidRequest {
            reason: "invalid_retry",
        }
        .into());
    }
    if busy == Some(true) {
        return Err(OwnerChatError::InvalidState("run_in_progress"));
    }
    let launch = sqlx::query_as::<_, StartLink>(
        "select r.execution_id,r.execution_generation,t.connection_id,t.control_incarnation
           from go_native_reservations r
           join go_native_transfer_intents t on t.command_id=r.command_id
          where r.start_anchor and r.conversation_id=$1 and r.owner_id=$2 and r.machine_id=$3
            and t.restore_generation=$4
            and not exists(select 1 from executions e
                           where e.conversation_id=r.conversation_id
                             and e.generation>r.execution_generation)",
    )
    .bind(conversation)
    .bind(owner)
    .bind(machine)
    .bind(context.restore)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(REFUSED)?;
    let control = ExecutionControl::capture(
        &context.registry,
        Scope {
            owner,
            machine,
            control: launch.connection_id,
            restore: context.restore,
        },
    )
    .filter(|control| control.incarnation() == launch.control_incarnation)
    .ok_or(OwnerChatError::MachineUnavailable)?;
    let data_key = context
        .registry
        .native_input_data(control.command_scope())
        .ok_or(OwnerChatError::MachineUnavailable)?;
    let (_, start) =
        load_start_launch_in_tx(&mut tx, owner, machine, conversation, launch.execution_id)
            .await?
            .ok_or(REFUSED)?;
    let binding = start_binding(&start).ok_or(REFUSED)?;
    let Some(Kind::GoNativeStart(body)) = &start.kind else {
        return Err(REFUSED);
    };
    let original = body.start.as_ref().ok_or(REFUSED)?;
    if original.permission_mode.is_empty()
        || (launch.execution_generation == 1) != original.native_conversation_id.is_empty()
        || !original
            .instructions
            .as_ref()
            .is_some_and(|instructions| instructions.mode == "clean")
    {
        return Err(REFUSED);
    }
    if let Some(intent) = intent {
        intent
            .validate_for(&binding.harness, &binding.model)
            .map_err(|_| OwnerChatError::InvalidField("go_intent"))?;
        if intent.kind != GoIntentKind::Explicit
            || intent.account.as_deref() != Some(&binding.usage_source)
        {
            return Err(OwnerChatError::InvalidState("go_intent_mismatch"));
        }
    }

    let native = NativeInputRequest {
        owner,
        conversation,
        execution: launch.execution_id,
        execution_generation: launch.execution_generation,
        binding: &binding,
        operation_id: Uuid::now_v7(),
        command_id: Uuid::now_v7(),
        input_id: Uuid::now_v7(),
        idempotency_key: &req.key,
        content: &req.content,
        received_at: req.received_at,
        correlation_id: correlation,
        origin: None,
        authority: OperationAuthority::DirectOwner { owner },
    };
    let command = validate_request(control, &native).map_err(submit_error)?;
    let result = submit_native_input_inner(
        &mut tx,
        &context.registry,
        control,
        &native,
        &command,
        &hash,
        &context.limits,
    )
    .await;
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(NativeInputError::Conflict) => {
            if let Some(submitted) = replay(&mut tx, req, &hash).await? {
                tx.rollback().await?;
                return Ok((submitted, None));
            }
            return Err(OwnerChatError::InvalidState("run_in_progress"));
        }
        Err(error) => return Err(submit_error(error)),
    };
    if outcome.replayed {
        tx.rollback().await?;
        return Ok((outcome.submitted, None));
    }
    let submitted = outcome.submitted;
    crate::drafts::clear_in_tx(&mut tx, conversation, device, correlation).await?;
    if submitted.input_seq == 1
        && conversations::auto_title_in_tx(&mut tx, owner, conversation, &req.content).await?
    {
        conversations::emit_attributes(&mut tx, owner, conversation, correlation).await?;
    }
    // Ключ общего журнала может быть вычищен раньше самого ввода.
    sqlx::query("update inputs set owner_response=$2 where id=$1")
        .bind(submitted.input_id)
        .bind(Json(&submitted))
        .execute(&mut *tx)
        .await?;
    let key = OperationKey {
        conversation,
        operation_id: native.operation_id,
        command: &command,
    };
    let (binding, deadline) = load_persisted_input_probe_binding_in_tx(
        &mut tx,
        &context.registry,
        control,
        key,
        &context.limits,
    )
    .await
    .map_err(submit_error)?
    .ok_or(REFUSED)?;
    if context.registry.native_input_data(control.command_scope()) != Some(data_key)
        || context.shutdown.is_cancelled()
    {
        return Err(OwnerChatError::MachineUnavailable);
    }
    tx.commit().await?;
    Ok((
        submitted,
        Some(Handoff {
            control,
            data_key,
            binding,
            deadline,
        }),
    ))
}

async fn replay(
    tx: &mut PgConnection,
    req: &SubmitMessage,
    hash: &[u8],
) -> Result<Option<SubmittedInput>, OwnerChatError> {
    match idempotency::lookup(tx, req.owner_id, &req.key, OPERATION, hash).await? {
        Begin::Replay(response) => {
            return parse_submitted(response).map(Some).map_err(submit_error);
        }
        Begin::Conflict => return Err(OwnerChatError::IdempotencyConflict),
        Begin::New => {}
    }
    #[derive(sqlx::FromRow)]
    struct StoredResponse {
        conversation_id: Uuid,
        submission_hash: Option<Vec<u8>>,
        owner_response: Option<Json<SubmittedInput>>,
    }
    let stored = sqlx::query_as::<_, StoredResponse>(
        "select conversation_id,submission_hash,owner_response from inputs
          where owner_id=$1 and client_idempotency_key=$2",
    )
    .bind(req.owner_id)
    .bind(&req.key)
    .fetch_optional(tx)
    .await?;
    match stored {
        None => Ok(None),
        Some(StoredResponse {
            conversation_id,
            submission_hash: Some(stored_hash),
            owner_response: Some(Json(response)),
        }) if conversation_id == req.conversation_id && stored_hash == hash => Ok(Some(response)),
        Some(_) => Err(OwnerChatError::IdempotencyConflict),
    }
}

fn submit_error(error: NativeInputError) -> OwnerChatError {
    use crate::quota_turns::TurnAssignmentError;
    match error {
        NativeInputError::Conflict => OwnerChatError::IdempotencyConflict,
        NativeInputError::Invalid(_) => OwnerChatError::InvalidField("content"),
        NativeInputError::Db(error)
        | NativeInputError::Approval(ApprovalError::Db(error))
        | NativeInputError::Reservation(
            ReservationError::Db(error)
            | ReservationError::Proof(ApprovalError::Db(error))
            | ReservationError::Assignment(TurnAssignmentError::Db(error)),
        ) => OwnerChatError::Db(error),
        NativeInputError::Refused | NativeInputError::Reservation(_) => REFUSED,
    }
}
