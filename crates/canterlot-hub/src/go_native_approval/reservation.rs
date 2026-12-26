use base64::{Engine as _, engine::general_purpose::STANDARD};
use canterlot_proto::go_native_execution::{
    valid_command, valid_native_fixed_operation, valid_native_input_switch,
};
use canterlot_proto::worker::v1::{Command, GoNativeExecutionBinding, GoPricing, command::Kind};
use prost::Message;
use serde_json::json;
use sqlx::{Acquire, Postgres, Transaction};
use uuid::Uuid;

use super::eligibility::check_proved_operation_in_tx;
use super::{
    ApprovalError, ExecutionControl, ExecutionMeasurement, NewOperationDecision,
    prove_execution_in_tx,
};
use crate::config::LimitsConfig;
use crate::quota_identity::QuotaPair;
use crate::quota_turns::{
    self, TurnAssignment, TurnAssignmentError, TurnBilling, TurnRegistration,
    TurnRegistrationOutcome, TurnState,
};
use crate::session::Registry;

#[derive(Debug, PartialEq, Eq)]
pub struct Reservation {
    pub command_id: Uuid,
    pub assignment: Option<TurnAssignment>,
}

#[derive(Debug, thiserror::Error)]
pub enum ReservationError {
    #[error(transparent)]
    Proof(#[from] ApprovalError),
    #[error(transparent)]
    Assignment(#[from] TurnAssignmentError),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

struct Operation<'a> {
    kind: &'static str,
    binding: &'a GoNativeExecutionBinding,
    conversation: Option<&'a str>,
    input: Option<Uuid>,
    running: Option<Uuid>,
    model: Option<&'a str>,
}

impl<'a> Operation<'a> {
    fn parse(command: &'a Command) -> Option<Self> {
        let mut operation = Self {
            kind: "",
            binding: match command.kind.as_ref()? {
                Kind::GoNativeStart(body) => body.binding.as_ref()?,
                Kind::GoNativeInput(body) => body.binding.as_ref()?,
                Kind::GoNativeSteer(body) => body.binding.as_ref()?,
                Kind::GoNativeCompact(body) => body.binding.as_ref()?,
                _ => return None,
            },
            conversation: None,
            input: None,
            running: None,
            model: None,
        };
        match command.kind.as_ref()? {
            Kind::GoNativeStart(body) => {
                operation.kind = "go_native_start";
                operation.conversation = Some(&body.start.as_ref()?.conversation_id);
            }
            Kind::GoNativeInput(body) => {
                let input = body.input.as_ref()?;
                operation.kind = "go_native_input";
                operation.conversation = Some(&input.conversation_id);
                operation.input = Some(input.input_id.parse().ok()?);
                operation.model = input
                    .settings
                    .as_ref()
                    .map(|settings| settings.model.as_str());
            }
            Kind::GoNativeSteer(body) => {
                let steer = body.steer.as_ref()?;
                operation.kind = "go_native_steer";
                operation.conversation = Some(&steer.conversation_id);
                operation.input = Some(steer.input_id.parse().ok()?);
                operation.running = Some(steer.expected_running_command_id.parse().ok()?);
            }
            Kind::GoNativeCompact(_) => operation.kind = "go_native_compact",
            _ => return None,
        }
        Some(operation)
    }

    fn charges_turn(&self) -> bool {
        matches!(self.kind, "go_native_input" | "go_native_compact")
    }
}

/// Резервировать точную операцию в транзакции READ COMMITTED до взятия
/// замков вызывающим. Результат удостоверяет запись, но не право на выдачу.
/// Отказ возвращает None и не оставляет частичных записей.
#[cfg_attr(not(any(test, feature = "testkit")), allow(dead_code))]
pub async fn reserve_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    conversation: Uuid,
    operation_id: Uuid,
    command: &Command,
    limits: &LimitsConfig,
) -> Result<Option<Reservation>, ReservationError> {
    if !valid_command(command) || conversation.is_nil() || operation_id.is_nil() {
        return Ok(None);
    }
    let Some(op) = Operation::parse(command) else {
        return Ok(None);
    };
    if op
        .conversation
        .is_some_and(|id| id != conversation.to_string())
        || (op.running.is_some() && op.binding.pricing != GoPricing::Free as i32)
    {
        return Ok(None);
    }
    let (Ok(command_id), Ok(execution), Ok(generation)) = (
        command.command_id.parse::<Uuid>(),
        command.execution_id.parse::<Uuid>(),
        i64::try_from(command.execution_generation),
    ) else {
        return Ok(None);
    };
    let Some(mut proof) = prove_execution_in_tx(tx, registry, control, op.binding, limits).await?
    else {
        return Ok(None);
    };
    let scope = control.scope();
    // Очередь берётся после доказательства и до строк исполнения и команд.
    let open: Option<bool> = sqlx::query_scalar(
        "select not q.closed from queue_state q join conversations c on c.id=q.conversation_id
          where c.id=$1 and c.owner_id=$2 and c.machine_id=$3 and c.harness=$4
            and c.trashed_at is null
            and ($5::text is null or c.workdir=$5)
            and not exists (select 1 from go_chat_bindings where conversation_id=c.id)
          for update of q",
    )
    .bind(conversation)
    .bind(scope.owner)
    .bind(scope.machine)
    .bind(&op.binding.harness)
    .bind(match command.kind.as_ref() {
        Some(Kind::GoNativeStart(body)) => body.start.as_ref().map(|start| start.workdir.as_str()),
        _ => None,
    })
    .fetch_optional(&mut **tx)
    .await?;
    if open != Some(true) {
        return Ok(None);
    }
    let state: Option<String> = sqlx::query_scalar(
        "select e.state from executions e
          where e.id=$1 and e.conversation_id=$2 and e.generation=$3
            and e.state in ('created','starting','running')
            and not exists (select 1 from executions n
                             where n.conversation_id=e.conversation_id and n.generation>e.generation)
            and not exists (select 1 from go_execution_bindings where execution_id=e.id)
            and not exists (select 1 from commands
                             where execution_id=e.id and kind in ('start_execution','go_start'))
          for update of e",
    )
    .bind(execution)
    .bind(conversation)
    .bind(generation)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(state) = state else { return Ok(None) };
    let binding = op.binding.encode_to_vec();
    let payload = json!({"native_command": STANDARD.encode(command.encode_to_vec())});
    let exact: Option<bool> = sqlx::query_scalar(
        "select r.command_id=$1 and c.kind=$2 and c.payload=$3 and c.dispatch_attempt=$4
                and r.conversation_id=$5 and r.execution_id=$6 and r.execution_generation=$7
                and r.machine_id=$8 and r.binding=$9 and r.activation_epoch=$10
                and r.confirmation_id=$11
           from go_native_reservations r join commands c on c.id=r.command_id
          where r.owner_id=$12 and r.operation_id=$13",
    )
    .bind(command_id)
    .bind(op.kind)
    .bind(&payload)
    .bind(command.dispatch_attempt as i32)
    .bind(conversation)
    .bind(execution)
    .bind(generation)
    .bind(scope.machine)
    .bind(&binding)
    .bind(proof.activation_epoch)
    .bind(proof.confirmation_id)
    .bind(scope.owner)
    .bind(operation_id)
    .fetch_optional(&mut **tx)
    .await?;

    let billing = match proof.measurement {
        ExecutionMeasurement::Free => TurnBilling::Free,
        ExecutionMeasurement::Paid(_) => TurnBilling::Paid,
    };
    let pair = QuotaPair::new("opencode", &op.binding.usage_source)
        .map_err(|_| TurnAssignmentError::Invalid("invalid native reservation pair"))?;
    if let Some(exact) = exact {
        if !exact {
            return Ok(None);
        }
        let assignment = quota_turns::turn_assignment_in_tx(tx, scope.owner, command_id).await?;
        if op.charges_turn() != assignment.is_some()
            || assignment.as_ref().is_some_and(|row| {
                row.state != TurnState::Assigned
                    || row.pair != pair
                    || row.billing != billing
                    || row.conversation_id != conversation
                    || row.harness != op.binding.harness
            })
        {
            return Ok(None);
        }
        return Ok(Some(Reservation {
            command_id,
            assignment,
        }));
    }

    let start = op.kind == "go_native_start";
    if start {
        if state != "created" {
            return Ok(None);
        }
    } else {
        let anchor: Option<Vec<u8>> = sqlx::query_scalar(
            "select binding from go_native_reservations
              where execution_id=$1 and start_anchor and activation_epoch=$2 and confirmation_id=$3",
        )
        .bind(execution)
        .bind(proof.activation_epoch)
        .bind(proof.confirmation_id)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(anchor) =
            anchor.and_then(|body| GoNativeExecutionBinding::decode(body.as_slice()).ok())
        else {
            return Ok(None);
        };
        let matching = if op.kind == "go_native_input" {
            valid_native_input_switch(&anchor, op.binding, op.model)
        } else {
            valid_native_fixed_operation(&anchor, op.binding)
        };
        if !matching {
            return Ok(None);
        }
    }
    let mut target: Option<Uuid> = None;
    if let Some(running) = op.running {
        // Очередь и назначение должны подтверждать текущий ход; одного UUID
        // из тела недостаточно. Вливание никогда не переносит платный резерв.
        target = sqlx::query_scalar(
            "select t.command_id
               from go_native_reservations t
               join quota_turn_assignments a on a.turn_id=t.command_id
               join go_native_reservations r on r.execution_id=t.execution_id
               join queue_state q on q.conversation_id=r.conversation_id
               join quota_turn_assignments ra on ra.turn_id=r.command_id
               join inputs i on i.id=q.run_slot_input_id and i.command_id=r.command_id
                            and i.conversation_id=r.conversation_id and i.owner_id=r.owner_id
              where t.execution_id=$1 and t.input_id=$2 and t.target_command_id is null
                and t.binding=$3 and r.binding=$3 and r.command_id=$4
                and r.command_id<>t.command_id and r.input_id=i.id
                and a.billing='free' and a.state='assigned' and ra.state='active'
                and q.run_slot='running'",
        )
        .bind(execution)
        .bind(op.input)
        .bind(&binding)
        .bind(running)
        .fetch_optional(&mut **tx)
        .await?;
        if target.is_none() {
            return Ok(None);
        }
    } else if let Some(input) = op.input {
        let exists: bool = sqlx::query_scalar("select exists (select 1 from inputs where id=$1)")
            .bind(input)
            .fetch_one(&mut **tx)
            .await?;
        if exists {
            return Ok(None);
        }
    }
    if !start {
        proof = match check_proved_operation_in_tx(tx, control, op.binding, proof).await? {
            NewOperationDecision::Free(proof) | NewOperationDecision::Paid { proof, .. } => proof,
            NewOperationDecision::Denied(_) => return Ok(None),
        };
    }
    let measurement = match &proof.measurement {
        ExecutionMeasurement::Free => None,
        ExecutionMeasurement::Paid(sample) => Some(json!({
            "attempt": sample.attempt, "connection_id": sample.connection_id,
            "hub_started_at": sample.hub_started_at, "hub_received_at": sample.hub_received_at,
            "worker_fetched_at": sample.worker_fetched_at,
            "completion_boundary": sample.completion_boundary,
        })),
    };
    let provenance = json!({
        "control": scope.control, "incarnation": control.incarnation(),
        "attempt_floor": proof.approval.attempt_floor,
        "checked_at": proof.checked_at, "measurement": measurement,
    });
    let mut write = tx.begin().await?;
    let result: Result<_, ReservationError> = async {
        let inserted = sqlx::query(
            "insert into commands (id,machine_id,conversation_id,execution_id,execution_generation,
                                   kind,payload,target_command_id,delivery_state,dispatch_attempt)
             values ($1,$2,$3,$4,$5,$6,$7,$8,'native_reserved',$9)
             on conflict (id) do nothing",
        )
        .bind(command_id)
        .bind(scope.machine)
        .bind(conversation)
        .bind(execution)
        .bind(generation)
        .bind(op.kind)
        .bind(payload)
        .bind(target)
        .bind(command.dispatch_attempt as i32)
        .execute(&mut *write)
        .await?;
        if inserted.rows_affected() != 1 {
            return Ok(None);
        }
        let inserted = sqlx::query(
            "insert into go_native_reservations
               (command_id,owner_id,operation_id,conversation_id,execution_id,execution_generation,
                machine_id,harness,binding,activation_epoch,confirmation_id,provenance,
                start_anchor,input_id,target_command_id,running_command_id)
             values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16)
             on conflict do nothing",
        )
        .bind(command_id)
        .bind(scope.owner)
        .bind(operation_id)
        .bind(conversation)
        .bind(execution)
        .bind(generation)
        .bind(scope.machine)
        .bind(&op.binding.harness)
        .bind(binding)
        .bind(proof.activation_epoch)
        .bind(proof.confirmation_id)
        .bind(provenance)
        .bind(start)
        .bind(op.input)
        .bind(target)
        .bind(op.running)
        .execute(&mut *write)
        .await?;
        if inserted.rows_affected() != 1 {
            return Ok(None);
        }
        let assignment = if op.charges_turn() {
            let outcome = quota_turns::register_turn_assignment_in_tx(
                &mut write,
                &TurnRegistration {
                    turn_id: command_id,
                    owner_id: scope.owner,
                    conversation_id: conversation,
                    harness: op.binding.harness.clone(),
                    pair,
                    billing,
                },
                proof.checked_at,
            )
            .await?;
            Some(match outcome {
                TurnRegistrationOutcome::Created(assignment) => assignment,
                TurnRegistrationOutcome::Replayed(_) => return Ok(None),
            })
        } else {
            None
        };
        Ok(Some(Reservation {
            command_id,
            assignment,
        }))
    }
    .await;
    if matches!(result, Ok(Some(_))) {
        write.commit().await?;
    } else {
        write.rollback().await?;
    }
    result
}
