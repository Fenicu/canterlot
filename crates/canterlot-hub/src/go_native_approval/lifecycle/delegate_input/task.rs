use super::*;
use crate::{
    delivery::submit::{SubmitInput, submit_service_note_in_tx},
    session::NativeCommandScope,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    PendingStart,
    PendingInput,
    Accepted,
    Held,
}

impl Status {
    pub(crate) fn apply(self, answer: &mut serde_json::Value) {
        let (status, hint) = match self {
            Self::PendingStart => (
                "pending_start",
                "The child and task are saved. The task is waiting for confirmed startup.",
            ),
            Self::PendingInput => (
                "pending_input",
                "The child is running. Delivery of the initial task is awaiting confirmation.",
            ),
            Self::Accepted => ("started", "The child accepted its initial task."),
            Self::Held => (
                "held",
                "The initial task is held because delivery was not confirmed. Inspect the original child.",
            ),
        };
        answer["status"] = json!(status);
        answer["hint"] = json!(hint);
    }
}

#[derive(sqlx::FromRow)]
struct Stored {
    state: String,
    input_state: Option<String>,
    expired: bool,
    granted: bool,
    owner_id: Uuid,
    machine_id: Uuid,
    connection_id: Uuid,
    control_incarnation: Uuid,
    restore_generation: Uuid,
    report_generation: String,
    data_key: Uuid,
}

impl Stored {
    fn status(&self, registry: &Registry) -> Status {
        if self.input_state.as_deref() == Some("accepted") {
            return Status::Accepted;
        }
        let current = self
            .report_generation
            .parse()
            .ok()
            .and_then(|report_generation| {
                registry.native_input_data(NativeCommandScope {
                    owner: self.owner_id,
                    machine: self.machine_id,
                    connection: self.connection_id,
                    restore: self.restore_generation,
                    incarnation: self.control_incarnation,
                    report_generation,
                })
            });
        if self.state == "held"
            || self.expired
            || !self.granted
            || current != Some(self.data_key)
            || matches!(
                self.input_state.as_deref(),
                Some("rejected" | "cancelled" | "acceptance_unconfirmed")
            )
        {
            Status::Held
        } else if self.state == "pending" {
            Status::PendingStart
        } else {
            Status::PendingInput
        }
    }
}

async fn load(conn: &mut PgConnection, child: Uuid) -> Result<Option<Stored>, sqlx::Error> {
    sqlx::query_as(
        "select t.state,i.state as input_state,t.deadline<=clock_timestamp() as expired,
                r.owner_id,r.machine_id,s.connection_id,s.control_incarnation,s.restore_generation,
                s.report_generation::text,t.data_key,
                (r.authority_origin='schedule' and r.authority_actor='owner') or
                exists(select 1 from go_native_owner_approvals a
                        where a.owner_id=r.owner_id and a.machine_id=r.machine_id
                          and a.delegation_grant_id=r.authority_grant_id and a.state='active') as granted
           from go_native_delegate_tasks t
           join go_native_reservations r on r.command_id=t.start_command_id
                and r.conversation_id=t.conversation_id and r.start_anchor
           join go_native_transfer_intents s on s.command_id=r.command_id
           left join inputs i on i.id=t.input_id and i.conversation_id=t.conversation_id
          where t.conversation_id=$1",
    )
    .bind(child)
    .fetch_optional(conn)
    .await
}

pub(super) async fn status(
    conn: &mut PgConnection,
    registry: &Registry,
    child: Uuid,
) -> Result<Status, sqlx::Error> {
    Ok(load(conn, child)
        .await?
        .map_or(Status::Held, |stored| stored.status(registry)))
}

pub(crate) async fn replay_status(
    conn: &mut PgConnection,
    registry: &Registry,
    child: Uuid,
) -> Result<Status, sqlx::Error> {
    let Some(stored) = load(conn, child).await? else {
        // Квитанции прежнего хаба могут остаться без брифа. Прочитанный
        // старый ввод учитывается, а новое право выдачи не возникает.
        let accepted: bool = sqlx::query_scalar(
            "select exists(select 1 from inputs i join go_native_reservations r using(command_id)
             where i.conversation_id=$1 and i.state='accepted' and r.authority_actor='delegate')",
        )
        .bind(child)
        .fetch_one(conn)
        .await?;
        return Ok(if accepted {
            Status::Accepted
        } else {
            Status::Held
        });
    };
    let status = stored.status(registry);
    if status == Status::Held {
        hold_in_tx(conn, child, None).await?;
        return self::status(conn, registry, child).await;
    }
    Ok(status)
}

pub(in crate::go_native_approval::lifecycle) async fn brief_completed_in_tx(
    conn: &mut PgConnection,
    child: Uuid,
    start: Uuid,
) -> Result<bool, sqlx::Error> {
    // Подтверждение уже выданного брифа может прийти после удержания.
    // Проверяем завершение именно его хода, не открывая выдачу повторно.
    sqlx::query_scalar(
        "select exists(select 1 from go_native_delegate_tasks t
           join go_native_reservations sr on sr.command_id=t.start_command_id and sr.start_anchor
                and sr.conversation_id=t.conversation_id
           join inputs i on i.id=t.input_id and i.conversation_id=t.conversation_id
                and i.owner_id=sr.owner_id
           join go_native_reservations r on r.command_id=i.command_id and r.input_id=i.id
                and r.conversation_id=i.conversation_id and r.owner_id=i.owner_id
                and r.execution_id=sr.execution_id and r.execution_generation=sr.execution_generation
                and r.authority_actor='delegate' and r.authority_actor=sr.authority_actor
                and r.authority_initiator=sr.authority_initiator and r.authority_grant_id=sr.authority_grant_id
           join runs n on n.input_command_id=i.command_id and n.execution_id=r.execution_id
                and n.conversation_id=i.conversation_id
          where t.conversation_id=$1 and t.start_command_id=$2 and t.state in ('input','held')
            and i.input_seq=1 and i.state='accepted' and n.finished_at is not null)",
    )
    .bind(child)
    .bind(start)
    .fetch_one(conn)
    .await
}

#[derive(Clone, Copy)]
pub(super) struct RefusedBrief {
    pub(super) start: Uuid,
    pub(super) input: Uuid,
    pub(super) command: Uuid,
}

impl RefusedBrief {
    async fn cancel_in_tx(
        self,
        conn: &mut PgConnection,
        owner: Uuid,
        child: Uuid,
    ) -> Result<(), sqlx::Error> {
        // Очередь ребёнка уже занята. Если выдача или другой исход успели
        // зафиксироваться, квитанцию и назначение оставляем журналу.
        let operation: Option<Uuid> = sqlx::query_scalar(
            "select sr.operation_id
               from go_native_delegate_tasks t
               join go_native_reservations sr on sr.command_id=t.start_command_id
                    and sr.conversation_id=t.conversation_id and sr.start_anchor
               join inputs i on i.id=t.input_id and i.conversation_id=t.conversation_id
                    and i.owner_id=sr.owner_id and i.input_seq=1
               join go_native_reservations r on r.command_id=i.command_id and r.input_id=i.id
                    and r.owner_id=i.owner_id and r.conversation_id=i.conversation_id
                    and r.execution_id=sr.execution_id and r.execution_generation=sr.execution_generation
                    and (r.authority_actor='delegate' or r.authority_origin='schedule')
                    and sr.authority_origin=r.authority_origin and sr.authority_actor=r.authority_actor
                    and r.authority_initiator=sr.authority_initiator
                    and r.authority_grant_id is not distinct from sr.authority_grant_id
               join commands c on c.id=r.command_id and c.kind='go_native_input'
                    and c.delivery_state='native_reserved' and c.dispatch_attempt=1
               join quota_turn_assignments a on a.turn_id=r.command_id and a.owner_id=r.owner_id
                    and a.conversation_id=r.conversation_id
              where t.conversation_id=$1 and sr.owner_id=$2 and t.start_command_id=$3
                and t.state in ('input','held') and i.id=$4 and i.command_id=$5
                and i.state='queued' and not i.cancel_requested
                and i.origin is not null and not i.owner_authored and not i.service_note
                and a.state='assigned' and a.transmission_started_at is null
                and not exists(select 1 from go_native_transfer_intents x where x.command_id=r.command_id)
                and not exists(select 1 from go_native_journal_facts f where f.command_id=r.command_id)",
        )
        .bind(child)
        .bind(owner)
        .bind(self.start)
        .bind(self.input)
        .bind(self.command)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(operation) = operation {
            cancel_queued_native_input_in_tx(conn, child, self.input, self.command, operation)
                .await?;
        }
        Ok(())
    }
}

pub(super) async fn hold_in_tx(
    conn: &mut PgConnection,
    child: Uuid,
    refusal: Option<RefusedBrief>,
) -> Result<(), sqlx::Error> {
    // Порядок совпадает с фиксацией нативного ввода, которая меняет ту же строку.
    let open: Option<Uuid> = sqlx::query_scalar(
        "select c.owner_id from conversations c join queue_state q on q.conversation_id=c.id
         where c.id=$1 and c.trashed_at is null for update of q",
    )
    .bind(child)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(owner) = open else {
        return Ok(());
    };
    if let Some(refusal) = refusal {
        refusal.cancel_in_tx(conn, owner, child).await?;
    }
    let held: Option<(Option<String>, Uuid, String)> = sqlx::query_as(
        "update go_native_delegate_tasks t set state='held'
          from go_native_reservations r
          where t.conversation_id=$1 and t.state in ('pending','input')
            and r.command_id=t.start_command_id and r.owner_id=$2
            and not exists(select 1 from inputs i
                            where i.id=t.input_id and i.conversation_id=$1 and i.state='accepted')
          returning t.brief,r.operation_id,r.authority_origin",
    )
    .bind(child)
    .bind(owner)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((brief, operation, origin)) = held else {
        return Ok(());
    };
    // Это запись закрытого служебного ввода только в ленте ребёнка. В
    // межсессионные уведомления и квитанцию исходный текст не выносится.
    let mut content = vec![ContentBlock::Text {
        text: if origin == "schedule" {
            "Задание расписания удержано. Доставка не подтверждена."
        } else {
            "Задание делегата удержано. Доставка не подтверждена."
        }
        .to_owned(),
    }];
    if let Some(brief) = brief {
        content.push(ContentBlock::Text { text: brief });
    }
    submit_service_note_in_tx(
        conn,
        &SubmitInput {
            owner_id: owner,
            conversation_id: child,
            idempotency_key: format!("native-delegate-held:{operation}"),
            content,
            received_at: Utc::now(),
            correlation_id: operation,
            origin: None,
        },
    )
    .await
    .map_err(|error| match error {
        SubmitError::Db(error) => error,
        _ => sqlx::Error::Protocol("native delegate held note failed".into()),
    })?;
    sqlx::query("update go_native_delegate_tasks set brief=null where conversation_id=$1")
        .bind(child)
        .execute(conn)
        .await?;
    Ok(())
}

pub(crate) async fn reconcile_abandoned(
    pool: &sqlx::PgPool,
    registry: &Registry,
) -> Result<(), sqlx::Error> {
    let pending: Vec<Uuid> = sqlx::query_scalar(
        "select t.conversation_id from go_native_delegate_tasks t
         join conversations c on c.id=t.conversation_id and c.trashed_at is null
         where t.state in ('pending','input')
           and not exists(select 1 from inputs i where i.id=t.input_id and i.state='accepted')
         order by t.deadline",
    )
    .fetch_all(pool)
    .await?;
    for child in pending {
        let mut tx = crate::db::begin(pool).await?;
        replay_status(&mut tx, registry, child).await?;
        tx.commit().await?;
    }
    Ok(())
}
