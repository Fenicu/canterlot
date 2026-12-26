//! Наблюдения за неизменяемой командой. Квитанция не меняет ни назначение,
//! ни право на отправку. Отзыв разрешения не стирает факты прошлой выдачи.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use canterlot_proto::{
    go_native_execution::valid_command,
    worker::v1::{Command, command::Kind},
};
use prost::Message;
use sqlx::PgConnection;
use uuid::Uuid;

pub(crate) enum Receipt {
    Stored,
    Rejected,
}

#[derive(sqlx::FromRow)]
struct Reserved {
    conversation_id: Uuid,
    execution_id: Uuid,
    execution_generation: i64,
    kind: String,
    envelope: String,
    binding: Vec<u8>,
    input_id: Option<Uuid>,
    source_profile_id: Option<Uuid>,
    restore_generation: Option<Uuid>,
}

impl Reserved {
    fn matches(&self, id: Uuid, machine: Uuid, attempt: i32) -> bool {
        let Some(command) = STANDARD
            .decode(&self.envelope)
            .ok()
            .and_then(|bytes| Command::decode(bytes.as_slice()).ok())
        else {
            return false;
        };
        if !valid_command(&command)
            || command.command_id != id.to_string()
            || command.execution_id != self.execution_id.to_string()
            || command.execution_generation != self.execution_generation as u64
            || command.dispatch_attempt != attempt as u32
        {
            return false;
        }
        let conversation = self.conversation_id.to_string();
        let binding = match (self.kind.as_str(), command.kind.as_ref()) {
            ("go_native_start", Some(Kind::GoNativeStart(body)))
                if self.input_id.is_none()
                    && body
                        .start
                        .as_ref()
                        .is_some_and(|s| s.conversation_id == conversation) =>
            {
                body.binding.as_ref()
            }
            ("go_native_input", Some(Kind::GoNativeInput(body)))
                if body.input.as_ref().is_some_and(|i| {
                    i.conversation_id == conversation
                        && self.input_id.is_some_and(|id| i.input_id == id.to_string())
                }) =>
            {
                body.binding.as_ref()
            }
            ("go_native_compact", Some(Kind::GoNativeCompact(body))) if self.input_id.is_none() => {
                body.binding.as_ref()
            }
            // Для вливания исходная выдача пока не предусмотрена.
            _ => return false,
        };
        binding.is_some_and(|b| {
            b.encode_to_vec() == self.binding
                && b.target_machine_id == machine.to_string()
                && self
                    .source_profile_id
                    .is_none_or(|id| b.source_profile_id == id.to_string())
                && self
                    .restore_generation
                    .is_none_or(|id| b.restore_generation == id.to_string())
        })
    }
}

/// Вызывающий держит курсор CJ. Сначала ждём очередь, затем читаем
/// резерв и исходную выдачу заново, в том числе после удаления разговора.
pub(crate) async fn receive(
    conn: &mut PgConnection,
    machine: Uuid,
    command: Uuid,
    attempt: i32,
    position: Option<(Uuid, i64)>,
    receipt: Receipt,
) -> Result<bool, sqlx::Error> {
    let Some((journal, seq)) = position else {
        return Ok(false);
    };
    let locked: Option<Uuid> = sqlx::query_scalar(
        "select q.conversation_id from queue_state q
           join go_native_reservations r on r.conversation_id=q.conversation_id
          where r.command_id=$1 and r.machine_id=$2 for update of q",
    )
    .bind(command)
    .bind(machine)
    .fetch_optional(&mut *conn)
    .await?;
    if locked.is_none() {
        return Ok(false);
    }
    let row: Option<Reserved> = sqlx::query_as(
        "select r.conversation_id,r.execution_id,r.execution_generation,c.kind,
                c.payload->>'native_command' as envelope,r.binding,r.input_id,
                i.source_profile_id,i.restore_generation
           from go_native_reservations r join commands c on c.id=r.command_id
           join machines m on m.id=r.machine_id and m.owner_id=r.owner_id
           left join go_native_transfer_intents i on i.command_id=r.command_id
          where r.command_id=$1 and r.machine_id=$2 and m.cj_journal_id=$3
            and c.dispatch_attempt=$4 and c.delivery_state='native_reserved'
            and (i.command_id is null or i.dispatch_attempt=$4)
            and r.start_anchor=(c.kind='go_native_start') and r.target_command_id is null
            and r.authority_actor is not null and c.payload->>'native_command' is not null",
    )
    .bind(command)
    .bind(machine)
    .bind(journal)
    .bind(attempt)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row.filter(|r| r.matches(command, machine, attempt)) else {
        return Ok(false);
    };
    // После Stored возможен отказ до передачи. Ни одно из наблюдений
    // не удостоверяет отсутствие исполнения и не снимает расход.
    let fact = match receipt {
        _ if row.source_profile_id.is_none() => "unissued",
        Receipt::Stored => "stored",
        Receipt::Rejected => "rejected",
    };
    sqlx::query(
        "insert into go_native_journal_facts(command_id,fact,journal_id,seq)
         values($1,$2,$3,$4) on conflict (command_id,fact) do nothing",
    )
    .bind(command)
    .bind(fact)
    .bind(journal)
    .bind(seq)
    .execute(conn)
    .await?;
    Ok(true)
}
