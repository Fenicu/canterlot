use super::*;
use crate::quota_lifecycle;
use crate::session::NativeCommandScope;

#[cfg_attr(not(any(test, feature = "testkit")), allow(dead_code))]
pub struct ReservedEligibility {
    pub scope: NativeCommandScope,
}

/// Текущие полномочия и расход для точного резерва в транзакции READ COMMITTED.
/// Вызывать с доверенной областью Control, захваченной до ожидания замков.
/// Порядок: владелец, машина, строка владельца, поколение, пара, затем
/// очередь и исполнение (если нужны вызывающему), команды и назначения.
/// Для проверки очереди и исполнения вызывающий сначала берёт префикс
/// через живое доказательство, затем эти замки, затем вызывает эту проверку.
/// Время проверки расхода берётся после ожидания замков. Вызывающий
/// удерживает замки до решения и повторяет проверку после нового ожидания.
/// Эффективная привязка, очередь, доступ к цели, жизненный цикл, история
/// выдачи и сама отправка проверяются отдельно.
#[cfg_attr(not(any(test, feature = "testkit")), allow(dead_code))]
pub async fn check_reserved_eligibility_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    key: OperationKey<'_>,
    limits: &LimitsConfig,
) -> Result<Option<ReservedEligibility>, ApprovalError> {
    let command = key.command;
    let Some(op) = Operation::parse(command).filter(|_| valid_command(command)) else {
        return Ok(None);
    };
    if op.running.is_some() && op.binding.pricing != GoPricing::Free as i32 {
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
    if proof.control != control {
        return Ok(None);
    }
    let scope = control.scope();
    // Строки резерва и его цели неизменяемы, но удаление должно ждать
    // решения вызывающего. Обе команды берутся в порядке UUID.
    let locked: Vec<Uuid> = sqlx::query_scalar(
        "select c.id from commands c join go_native_reservations r on r.command_id=c.id
          where r.owner_id=$2 and (c.id=$1 or c.id=(
                select target_command_id from go_native_reservations where command_id=$1))
          order by c.id for key share of c,r",
    )
    .bind(command_id)
    .bind(scope.owner)
    .fetch_all(&mut **tx)
    .await?;
    if locked.len() != 1 + usize::from(op.running.is_some())
        || !revalidate_proved_authority_in_tx(tx, key, &op, command_id, &proof).await?
    {
        return Ok(None);
    }

    let exact: bool = sqlx::query_scalar(
        "select exists(
            select 1 from go_native_reservations r join commands c on c.id=r.command_id
            where r.command_id=$1 and c.dispatch_attempt=$2 and r.execution_id=$3
              and r.execution_generation=$4 and r.harness=$5
              and r.input_id is not distinct from $6 and r.running_command_id is not distinct from $7
              and (r.target_command_id is null or exists (
                  select 1 from go_native_reservations t join commands tc on tc.id=t.command_id
                   where t.command_id=r.target_command_id and tc.kind='go_native_input'
                     and t.owner_id=r.owner_id and t.conversation_id=r.conversation_id
                     and t.execution_id=r.execution_id and t.execution_generation=r.execution_generation
                     and t.binding=r.binding and t.input_id=r.input_id
                     and t.activation_epoch=r.activation_epoch and t.confirmation_id=r.confirmation_id))
        )",
    )
    .bind(command_id)
    .bind(command.dispatch_attempt as i32)
    .bind(execution)
    .bind(generation)
    .bind(&op.binding.harness)
    .bind(op.input)
    .bind(op.running)
    .fetch_one(&mut **tx)
    .await?;
    if !exact {
        return Ok(None);
    }

    if op.charges_turn() {
        let billing = match &proof.measurement {
            ExecutionMeasurement::Free => TurnBilling::Free,
            ExecutionMeasurement::Paid(_) => TurnBilling::Paid,
        };
        let assigned: Option<Uuid> = sqlx::query_scalar(
            "select turn_id from quota_turn_assignments
              where turn_id=$1 and owner_id=$2 and conversation_id=$3 and harness=$4
                and subscription='opencode' and account=$5 and billing=$6 and state='assigned'
                and transmission_started_at is null
              for update",
        )
        .bind(command_id)
        .bind(scope.owner)
        .bind(key.conversation)
        .bind(&op.binding.harness)
        .bind(&op.binding.usage_source)
        .bind(billing.as_str())
        .fetch_optional(&mut **tx)
        .await?;
        if assigned.is_none() {
            return Ok(None);
        }
    }

    proof.checked_at = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut **tx)
        .await?;
    if let ExecutionMeasurement::Paid(snapshot) = &proof.measurement {
        let current = quota_lifecycle::current_go_snapshot_in_tx(
            tx,
            scope.owner,
            &op.binding.usage_source,
            proof.checked_at,
            quota_lifecycle::snapshot_max_age(limits),
        )
        .await?;
        if !current.is_ok_and(|current| current.snapshot == **snapshot) {
            return Ok(None);
        }
    }
    let decision = check_proved_operation_in_tx(
        tx,
        control,
        op.binding,
        proof,
        PaidProjection::CurrentWorkload,
    )
    .await?;
    let proof = match decision {
        NewOperationDecision::Free(proof) | NewOperationDecision::Paid { proof, .. } => proof,
        NewOperationDecision::Denied(_) => return Ok(None),
    };
    let still_live = registry
        .native_catalog_snapshot(scope.owner, scope.machine, scope.control, scope.restore)
        .is_some_and(|live| {
            live.incarnation == proof.control.incarnation()
                && live.report_generation == proof.control.report_generation
        });
    Ok(still_live.then(|| ReservedEligibility {
        scope: proof.command_scope(),
    }))
}
