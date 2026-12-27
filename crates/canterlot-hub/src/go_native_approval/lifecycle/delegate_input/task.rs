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
        hold_in_tx(conn, child).await?;
        return self::status(conn, registry, child).await;
    }
    Ok(status)
}

pub(crate) async fn hold_in_tx(conn: &mut PgConnection, child: Uuid) -> Result<(), sqlx::Error> {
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
    let held: Option<(Option<String>, Uuid)> = sqlx::query_as(
        "update go_native_delegate_tasks t set state='held'
          from go_native_reservations r
          where t.conversation_id=$1 and t.state in ('pending','input')
            and r.command_id=t.start_command_id and r.owner_id=$2
            and not exists(select 1 from inputs i
                            where i.id=t.input_id and i.conversation_id=$1 and i.state='accepted')
          returning t.brief,r.operation_id",
    )
    .bind(child)
    .bind(owner)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((brief, operation)) = held else {
        return Ok(());
    };
    // Это запись закрытого служебного ввода только в ленте ребёнка. В
    // межсессионные уведомления и квитанцию исходный текст не выносится.
    let mut content = vec![ContentBlock::Text {
        text: "Задание делегата удержано. Доставка не подтверждена.".to_owned(),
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
