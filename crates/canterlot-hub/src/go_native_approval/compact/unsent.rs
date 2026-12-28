use base64::{Engine as _, engine::general_purpose::STANDARD};
use canterlot_proto::{
    go_native_execution::valid_command,
    worker::v1::{GoNativeCompact, GoPricing},
};
use chrono::Utc;
use prost::Message;

use super::*;
use crate::{blocks::ExecutionRef, quota_turns};

/// Билет остался у производителя после отказа очереди или у единственного
/// читателя после отказа до yield. Отсутствие квитанции само по себе этого
/// не доказывает.
pub(crate) async fn settle_refusal(pool: &PgPool, handoff: Handoff, command: &Command) {
    // После отката из-за конкуренции сохраняем билет и заново проверяем
    // все свидетельства в новой транзакции. Срок общий для всех попыток.
    let settlement = async {
        let mut retries = 0;
        loop {
            match settle(pool, &handoff, command).await {
                Err(ControlError::Db(error)) if retries < 2 && contention(&error) => {
                    retries += 1;
                    tokio::time::sleep(crate::db::retry_delay(handoff.correlation, retries)).await;
                }
                result => break result,
            }
        }
    };
    let error = match tokio::time::timeout(COMPACT_TIMEOUT, settlement).await {
        Ok(Ok(())) => return,
        Ok(Err(ControlError::Db(error))) => crate::dberr::describe(&error).to_string(),
        Ok(Err(error)) => error.to_string(),
        Err(error) => error.to_string(),
    };
    tracing::warn!(
        correlation_id = %handoff.correlation,
        command_id = %command.command_id,
        %error,
        "native compact refusal settlement failed"
    );
}

fn contention(error: &sqlx::Error) -> bool {
    crate::db::is_transient(error)
        || matches!(error, sqlx::Error::Database(db) if db.code().as_deref() == Some("55P03"))
}

async fn settle(pool: &PgPool, handoff: &Handoff, command: &Command) -> Result<(), ControlError> {
    let Some(Kind::GoNativeCompact(GoNativeCompact {
        binding: Some(binding),
        ..
    })) = &command.kind
    else {
        return Ok(());
    };
    if command.dispatch_attempt != 1 || !valid_command(command) {
        return Ok(());
    }
    let (Ok(id), Ok(execution), Ok(generation)) = (
        command.command_id.parse::<Uuid>(),
        command.execution_id.parse::<Uuid>(),
        i64::try_from(command.execution_generation),
    ) else {
        return Ok(());
    };
    let billing = match GoPricing::try_from(binding.pricing) {
        Ok(GoPricing::Paid) => "paid",
        Ok(GoPricing::Free) => "free",
        _ => return Ok(()),
    };
    let scope = handoff.scope();
    let mut tx = crate::db::begin(pool).await?;
    sqlx::query("set local lock_timeout = '300ms'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("set local statement_timeout = '800ms'")
        .execute(&mut *tx)
        .await?;
    // Уборка разговора и новые операции берут владельца до очереди.
    // Отмена назначения не берёт замок пары или опроса под очередью.
    crate::conversations::lock_owner(&mut tx, scope.owner).await?;
    control::lock_conversation(&mut tx, scope.owner, handoff.conversation).await?;
    let exact: Option<Uuid> = sqlx::query_scalar(
        "select c.id from commands c
           join go_native_reservations r on r.command_id=c.id
           join go_native_transfer_intents i on i.command_id=r.command_id
           join quota_turn_assignments a on a.turn_id=r.command_id
          where c.id=$1 and c.kind='go_native_compact' and c.delivery_state='native_reserved'
            and c.dispatch_attempt=1 and r.authority_actor='owner' and r.authority_initiator=$2
            and r.owner_id=$2 and r.conversation_id=$3 and c.conversation_id=$3
            and r.operation_id=$4 and r.machine_id=$5 and c.machine_id=$5
            and r.execution_id=$6 and c.execution_id=$6
            and r.execution_generation=$7 and c.execution_generation=$7
            and not r.start_anchor and r.input_id is null and r.target_command_id is null
            and c.payload=jsonb_build_object('native_command',$8::text) and r.binding=$9
            and i.issuance_id=$10 and i.connection_id=$11 and i.control_incarnation=$12
            and i.report_generation=$13::text::numeric and i.restore_generation=$14
            and i.dispatch_attempt=1 and i.source_profile_id::text=$15
            and a.owner_id=$2 and a.conversation_id=$3 and a.harness=r.harness
            and a.subscription='opencode' and a.account=$16 and a.billing=$17
            and c.dispatch_claimed_at is null and c.last_status is null and c.last_status_rank=0
            and c.stored_at is null and c.machine_stored_at_ms is null
            and c.completed_at is null and c.result is null
          for update of c,r",
    )
    .bind(id)
    .bind(scope.owner)
    .bind(handoff.conversation)
    .bind(handoff.operation)
    .bind(scope.machine)
    .bind(execution)
    .bind(generation)
    .bind(STANDARD.encode(command.encode_to_vec()))
    .bind(binding.encode_to_vec())
    .bind(handoff.issuance)
    .bind(scope.connection)
    .bind(scope.incarnation)
    .bind(scope.report_generation.to_string())
    .bind(scope.restore)
    .bind(&binding.source_profile_id)
    .bind(&binding.usage_source)
    .bind(billing)
    .fetch_optional(&mut *tx)
    .await?;
    if exact.is_none()
        || !protect_start(&mut tx, handoff.start).await?
        || !journals_consistent(&mut tx, handoff, id).await?
    {
        return Ok(());
    }

    let cancelled =
        quota_turns::cancel_turn_before_transmission_in_tx(&mut tx, scope.owner, id, Utc::now())
            .await
            .map_err(|error| reservation_error(ReservationError::Assignment(error)))?;
    if cancelled.changed() {
        control::on_compaction_done_in_tx(
            &mut tx,
            &ExecutionRef {
                execution_id: execution,
                conversation_id: handoff.conversation,
                machine_id: scope.machine,
            },
            generation,
            false,
            handoff.correlation,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

async fn journals_consistent(
    conn: &mut PgConnection,
    handoff: &Handoff,
    command: Uuid,
) -> Result<bool, sqlx::Error> {
    // После замков читаем новый снимок. Встречная запись или потеря журнала
    // оставляет назначение для обычной сверки.
    sqlx::query_scalar(
        "select not exists(select 1 from go_native_input_facts where command_id=$1)
            and not exists(select 1 from go_native_journal_facts where command_id=$1)
            and not exists(select 1 from go_native_screened_records where command_id=$1)
            and not exists(select 1 from go_native_journal_facts
                where command_id=$2 and fact in ('unissued','rejected','disputed'))
            and not exists(
                select 1 from go_native_journal_facts f left join journal_cursors j
                  on j.journal_id=f.journal_id and j.machine_id=$3
                where f.command_id=$2 and f.fact in ('stored','running')
                  and (j.journal_id is null or j.closed or j.discarded
                    or j.committed_seq<f.seq or exists (
                        select 1 from journal_losses l where l.journal_id=f.journal_id))
            )",
    )
    .bind(command)
    .bind(handoff.start)
    .bind(handoff.scope().machine)
    .fetch_one(conn)
    .await
}
