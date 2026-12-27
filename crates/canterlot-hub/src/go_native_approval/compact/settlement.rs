use canterlot_proto::worker::v1::{CompactionState, CompactionStatus, record_body::Body};
use chrono::Utc;
use sqlx::PgConnection;
use uuid::Uuid;

use super::super::{
    journal::{Position, Reserved},
    lifecycle::{
        NativeInputAuthority, record_input_fact_in_tx, turn_error, valid_native_journal_in_tx,
    },
};
use crate::{blocks::ExecutionRef, delivery::control, ingest::IngestError, quota_turns};

pub(crate) fn command_id(body: &Body) -> Option<Uuid> {
    let Body::CompactionStatus(status) = body else {
        return None;
    };
    status.command_id.parse().ok()
}

// Как и у ввода, пару учёта берём до очереди, даже если итог пришёл
// после замены профиля. Доказательство выдачи проверяется при применении.
pub(crate) async fn authority(
    conn: &mut PgConnection,
    machine: Uuid,
    command: Uuid,
) -> Result<Option<NativeInputAuthority>, sqlx::Error> {
    sqlx::query_as(
        "select a.owner_id,a.subscription,a.account,a.billing
           from commands c join go_native_reservations r on r.command_id=c.id
           join quota_turn_assignments a on a.turn_id=r.command_id and a.owner_id=r.owner_id
              and a.conversation_id=r.conversation_id and a.harness=r.harness
          where c.id=$1 and c.machine_id=$2 and r.machine_id=$2
            and c.kind='go_native_compact' and c.delivery_state='native_reserved'
            and r.authority_actor='owner' and not r.start_anchor
            and r.input_id is null and r.target_command_id is null",
    )
    .bind(command)
    .bind(machine)
    .fetch_optional(conn)
    .await
}

pub(crate) enum Origin {
    Control,
    Supervisor(Uuid),
}

#[derive(sqlx::FromRow)]
struct Issued {
    #[sqlx(flatten)]
    envelope: Reserved,
    owner_id: Uuid,
    execution_id: Uuid,
    conversation_id: Uuid,
    execution_generation: i64,
}

pub(crate) struct Applied {
    pub ignored: bool,
    pub poll: bool,
}

const IGNORED: Applied = Applied {
    ignored: true,
    poll: false,
};

pub(crate) async fn apply(
    conn: &mut PgConnection,
    machine: Uuid,
    origin: Origin,
    position: Position<'_>,
    fact: &CompactionStatus,
    correlation: Uuid,
) -> Result<Applied, IngestError> {
    let command = fact
        .command_id
        .parse::<Uuid>()
        .map_err(|_| IngestError::InvalidRecord)?;
    let attempt = i32::try_from(fact.dispatch_attempt).map_err(|_| IngestError::InvalidRecord)?;
    let state = CompactionState::try_from(fact.state).map_err(|_| IngestError::InvalidRecord)?;
    let (execution, cj) = match origin {
        Origin::Supervisor(execution) => (Some(execution), None),
        Origin::Control if state == CompactionState::Failed => (None, Some(position.journal)),
        // CJ сообщает о потере сопровождения. Успех и отказ до работы
        // удостоверяет только исходный журнал сопровождения.
        Origin::Control => return Ok(IGNORED),
    };
    let locked: Option<Uuid> = sqlx::query_scalar(
        "select q.conversation_id from queue_state q
           join go_native_reservations r on r.conversation_id=q.conversation_id
          where r.command_id=$1 and r.machine_id=$2
            and ($3::uuid is null or r.execution_id=$3) for update of q",
    )
    .bind(command)
    .bind(machine)
    .bind(execution)
    .fetch_optional(&mut *conn)
    .await?;
    if locked.is_none() {
        return Ok(IGNORED);
    }

    let issued: Option<Issued> = sqlx::query_as(
        "select r.owner_id,r.conversation_id,r.execution_id,r.execution_generation,c.kind,
                c.payload->>'native_command' as envelope,r.binding,r.input_id,
                i.issuance_id,i.source_profile_id,i.restore_generation
           from go_native_reservations r join commands c on c.id=r.command_id
           join go_native_transfer_intents i on i.command_id=r.command_id
           join machines m on m.id=r.machine_id and m.owner_id=r.owner_id
          where r.command_id=$1 and r.machine_id=$2 and c.machine_id=$2
            and c.kind='go_native_compact' and c.delivery_state='native_reserved'
            and c.dispatch_attempt=$3 and i.dispatch_attempt=$3 and i.issuance_id=any($4)
            and r.authority_actor='owner' and not r.start_anchor
            and r.input_id is null and r.target_command_id is null
            and ($5::uuid is null or m.cj_journal_id=$5)
            and exists(select 1 from quota_turn_assignments a where a.turn_id=c.id
                and a.owner_id=r.owner_id and a.conversation_id=r.conversation_id
                and a.harness=r.harness and a.state not in ('completed','cancelled'))
            and not exists(select 1 from go_native_journal_facts f where f.command_id=c.id
                and f.fact in ('unissued','rejected','disputed'))
          for update of c",
    )
    .bind(command)
    .bind(machine)
    .bind(attempt)
    .bind(position.intents)
    .bind(cj)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(issued) = issued.filter(|row| row.envelope.matches(command, machine, attempt)) else {
        return Ok(IGNORED);
    };
    if execution.is_some()
        && !valid_native_journal_in_tx(
            conn,
            machine,
            position.journal,
            issued.execution_id,
            issued.execution_generation,
        )
        .await?
    {
        return Ok(IGNORED);
    }

    let observed = match state {
        CompactionState::SentToAgent => "transmission",
        CompactionState::Completed => "finished",
        CompactionState::Failed => "unconfirmed",
        CompactionState::NotApplicable
        | CompactionState::Superseded
        | CompactionState::RejectedStale => "adapter_rejected",
        CompactionState::Unspecified => return Err(IngestError::InvalidRecord),
    };
    // Команда и резерв неизменяемы. Храним позицию и вид свидетельства
    // отдельно, как для нативного ввода, и применяем расход в той же транзакции.
    if !record_input_fact_in_tx(conn, command, observed, position.journal, position.seq).await? {
        return Ok(IGNORED);
    }

    let now = Utc::now();
    let mut poll = false;
    match state {
        CompactionState::SentToAgent => {
            quota_turns::mark_turn_transmission_started_in_tx(conn, issued.owner_id, command, now)
                .await
                .map_err(turn_error)?;
        }
        CompactionState::Completed => {
            poll = quota_turns::complete_turn_in_tx(conn, issued.owner_id, command, now)
                .await
                .map_err(turn_error)?
                .advanced_completion();
        }
        CompactionState::Failed => {
            // Отказ может означать потерю ответа после записи в CLI.
            quota_turns::mark_turn_uncertain_in_tx(conn, issued.owner_id, command, now)
                .await
                .map_err(turn_error)?;
        }
        CompactionState::NotApplicable
        | CompactionState::Superseded
        | CompactionState::RejectedStale => {
            quota_turns::cancel_turn_before_transmission_in_tx(conn, issued.owner_id, command, now)
                .await
                .map_err(turn_error)?;
        }
        CompactionState::Unspecified => return Err(IngestError::InvalidRecord),
    }

    // Неудача CJ не заменяет терминальный ответ SJ: он ещё может прийти.
    if execution.is_some() && state != CompactionState::SentToAgent {
        let run = ExecutionRef {
            execution_id: issued.execution_id,
            conversation_id: issued.conversation_id,
            machine_id: machine,
        };
        control::on_compaction_done_in_tx(
            conn,
            &run,
            issued.execution_generation,
            state == CompactionState::Completed,
            correlation,
        )
        .await?;
    }
    Ok(Applied {
        ignored: false,
        poll,
    })
}
