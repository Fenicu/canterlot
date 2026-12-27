use super::{
    GO_SUBSCRIPTION, Kind, LockedQueue, PauseReason, RunSlot, decode_native_command,
    historical_launch_journal_in_tx, journal_lost_in_tx, load_native_input_base_in_tx,
    native_input_authority_in_tx, native_launch_journal_in_tx, valid_native_cj_journal_in_tx,
    validate_native_input_command,
};
use crate::blocks::ExecutionRef;
use sqlx::PgConnection;
use uuid::Uuid;

pub(crate) enum Retirement<'a> {
    SupervisorClosed { journal: Uuid, reason: &'a str },
    WorkerDrained { cj: Uuid },
}

/// После потери владения обычный исход из SJ может быть отклонён, а сам
/// журнал уже закрыт к приходу подтверждения гибели или перезагрузки из CJ.
/// Воркер сообщает исход после выдачи доступного хвоста SJ. Связь с запуском
/// проверяем по началу SJ. Ни одна из границ не доказывает передачу или её отсутствие.
///
/// Курсор открытого SJ взят напрямую либо перед очередью на пути конца из CJ.
/// Под очередью читаем назначение без нового замка пары и ничего в нём не меняем.
pub(crate) async fn release_in_tx(
    conn: &mut PgConnection,
    run: &ExecutionRef,
    generation: i64,
    retirement: Retirement<'_>,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let Some(mut queue) = sqlx::query_as::<_, LockedQueue>(
        "select * from queue_state where conversation_id=$1 for update",
    )
    .bind(run.conversation_id)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(false);
    };
    let RunSlot::Dispatching { input_id, attempt } = queue.slot()? else {
        return Ok(false);
    };
    let Some(command_id) = sqlx::query_scalar(
        "select command_id from go_native_reservations
          where input_id=$1 and target_command_id is null and execution_id=$2
            and execution_generation=$3 and conversation_id=$4 and machine_id=$5",
    )
    .bind(input_id)
    .bind(run.execution_id)
    .bind(generation)
    .bind(run.conversation_id)
    .bind(run.machine_id)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(false);
    };
    let Some(base) = load_native_input_base_in_tx(conn, run.machine_id, command_id).await? else {
        return Ok(false);
    };
    let Some(command) = base.envelope.as_deref().and_then(decode_native_command) else {
        return Ok(false);
    };
    let Some(Kind::GoNativeInput(input)) = command.kind.as_ref() else {
        return Ok(false);
    };
    let Some(binding) = input.binding.as_ref() else {
        return Ok(false);
    };
    if command.command_id != command_id.to_string()
        || !validate_native_input_command(&base, binding, &command, Some(attempt))
        || !matches!(
            base.input_state.as_str(),
            "dispatched" | "on_machine" | "transmitting"
        )
    {
        return Ok(false);
    }
    let Some(authority) = native_input_authority_in_tx(conn, run.machine_id, command_id).await?
    else {
        return Ok(false);
    };
    if authority.billing != "paid"
        || authority.subscription != GO_SUBSCRIPTION
        || authority.account != binding.usage_source
    {
        return Ok(false);
    }
    let issued: bool = sqlx::query_scalar(
        "select exists(select 1 from go_native_transfer_intents i
           join quota_turn_assignments a on a.turn_id=i.command_id
          where i.command_id=$1 and i.dispatch_attempt=$2
            and i.source_profile_id::text=$3 and i.restore_generation::text=$4
            and a.state in ('assigned','active','uncertain'))",
    )
    .bind(command_id)
    .bind(attempt)
    .bind(&binding.source_profile_id)
    .bind(&binding.restore_generation)
    .fetch_one(&mut *conn)
    .await?;
    if !issued {
        return Ok(false);
    }
    let terminal_outcome: Option<String> = sqlx::query_scalar(
        "select outcome from executions where id=$1 and conversation_id=$2 and generation=$3
          and state in ('stopped','failed')",
    )
    .bind(run.execution_id)
    .bind(run.conversation_id)
    .bind(generation)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    let Some(outcome) = terminal_outcome else {
        return Ok(false);
    };
    let closes_execution = match retirement {
        Retirement::SupervisorClosed { journal, reason } => {
            (outcome == reason || (outcome == "hibernated" && reason == "user_stop"))
                && native_launch_journal_in_tx(conn, run.machine_id, run.execution_id, generation)
                    .await?
                    == Some(journal)
                && !journal_lost_in_tx(conn, journal).await?
        }
        Retirement::WorkerDrained { cj } => {
            valid_native_cj_journal_in_tx(conn, run.machine_id, cj).await?
                && historical_launch_journal_in_tx(
                    conn,
                    run.machine_id,
                    run.execution_id,
                    generation,
                )
                .await?
                .is_some()
        }
    };
    if !closes_execution {
        return Ok(false);
    }

    // Пауза сообщает неопределённость. Состояние ввода хранит последнее
    // наблюдение и не открывает «повторить как новое» без факта SJ.
    let pause = PauseReason::UnconfirmedDelivery { input_id };
    if !queue.pause_reasons.0.contains(&pause) {
        queue.pause_reasons.0.push(pause);
    }
    queue
        .save(conn, &RunSlot::Free, Some(run.execution_id), correlation_id)
        .await?;
    Ok(true)
}
