use std::{sync::Arc, time::Duration};

use tokio::sync::broadcast;

use super::{
    grant::load_persisted_input_probe_binding_in_tx,
    owner_input::{Context, Handoff, HandoffError},
    *,
};
use crate::{
    bus::Notice,
    go_native_approval::journal::START_NOTICE,
    session_tools::{access, origin},
};

pub(crate) mod task;

const WINDOW: Duration = Duration::from_secs(30);
const CHECK_INTERVAL: Duration = Duration::from_secs(1);

pub(crate) async fn current_sender_in_tx(
    tx: &mut PgConnection,
    registry: &Registry,
    authority: OperationAuthority,
    operation: Uuid,
    conversation: Uuid,
    limits: &LimitsConfig,
) -> Result<bool, sqlx::Error> {
    match authority {
        OperationAuthority::Schedule {
            owner,
            run,
            grant_id,
        } => {
            if run != operation {
                return Ok(false);
            }
            crate::go_native_approval::schedule::current(
                tx,
                registry,
                limits,
                owner,
                run,
                conversation,
                grant_id,
            )
            .await
        }
        OperationAuthority::DirectOwner { .. } => Ok(true),
        OperationAuthority::DirectDelegate { owner, sender, .. } => {
            crate::session_tools::spawn::native::sender_allowed(
                tx,
                registry,
                owner,
                sender,
                operation,
                conversation,
            )
            .await
        }
    }
}

pub(crate) struct Launch {
    pub(crate) control: ExecutionControl,
    pub(crate) data_key: Uuid,
    pub(crate) conversation: Uuid,
    pub(crate) operation: Uuid,
    pub(crate) authority: OperationAuthority,
    pub(crate) frame: Command,
}

enum Outcome {
    Accepted,
    Refused(task::RefusedBrief),
}

impl Launch {
    pub(crate) async fn stage(
        &self,
        conn: &mut PgConnection,
        brief: &str,
        chain_depth: i32,
    ) -> Result<(), sqlx::Error> {
        let staged = sqlx::query(
            "insert into go_native_delegate_tasks
                 (conversation_id,start_command_id,data_key,deadline,chain_depth,brief)
             select r.conversation_id,r.command_id,$3,clock_timestamp()+$4 * interval '1 second',$5,$6
               from go_native_reservations r where r.conversation_id=$1 and r.command_id=$2
                 and r.start_anchor and (r.authority_actor='delegate' or r.authority_origin='schedule')",
        )
        .bind(self.conversation)
        .bind(self.start_id())
        .bind(self.data_key)
        .bind(WINDOW.as_secs_f64())
        .bind(chain_depth)
        .bind(brief)
        .execute(conn)
        .await?;
        if staged.rows_affected() != 1 {
            return Err(sqlx::Error::Protocol(
                "native delegate task lacks its Start anchor".into(),
            ));
        }
        Ok(())
    }

    fn start_id(&self) -> Uuid {
        self.frame.command_id.parse().expect("persisted Start")
    }

    pub(crate) async fn submit(
        &self,
        context: &Context,
        mut notices: broadcast::Receiver<Arc<Notice>>,
        enqueued: bool,
    ) {
        let outcome = if enqueued {
            tokio::select! {
                _ = context.shutdown.cancelled() => None,
                result = tokio::time::timeout(WINDOW, self.run(context, &mut notices)) =>
                    result.ok().and_then(Result::ok),
            }
        } else {
            None
        };
        let refusal = match outcome {
            Some(Outcome::Accepted) => return,
            Some(Outcome::Refused(brief)) => Some(brief),
            None => None,
        };
        self.hold(context, refusal).await;
    }

    /// После паники выдача могла состояться. Не повторяем её и не снимаем
    /// фактическое принятие ввода, если его уже подтвердил журнал.
    pub(crate) async fn hold_after_panic(&self, context: &Context) {
        self.hold(context, None).await;
    }

    async fn hold(&self, context: &Context, refusal: Option<task::RefusedBrief>) {
        let held = async {
            let mut tx = crate::db::begin(&context.pool).await?;
            task::hold_in_tx(&mut tx, self.conversation, refusal).await?;
            tx.commit().await
        };
        if !matches!(
            tokio::time::timeout(Duration::from_secs(5), held).await,
            Ok(Ok(()))
        ) {
            tracing::warn!(correlation_id = %self.operation, "native delegate held state will be reconciled");
        }
    }

    async fn run(
        &self,
        context: &Context,
        notices: &mut broadcast::Receiver<Arc<Notice>>,
    ) -> Result<Outcome, NativeInputError> {
        if !self.establishment_observed(context, notices).await? {
            return Err(NativeInputError::Refused);
        }
        let handoff = self.accept(context).await?;
        match handoff.deliver(context).await {
            Ok(()) => {}
            Err(HandoffError::RefusedBeforeIssue) => {
                return Ok(Outcome::Refused(task::RefusedBrief {
                    start: self.start_id(),
                    input: handoff.binding.input_id,
                    command: handoff.binding.command_id,
                }));
            }
            Err(HandoffError::Unconfirmed) => return Err(NativeInputError::Refused),
        }
        let scope = Scope::Conversation {
            id: self.conversation,
        }
        .key();
        loop {
            let mut conn = context.pool.acquire().await?;
            match task::status(&mut conn, &context.registry, self.conversation).await? {
                task::Status::Accepted => return Ok(Outcome::Accepted),
                task::Status::Held => return Err(NativeInputError::Refused),
                _ => {}
            }
            drop(conn);
            wait_for_notice(notices, &scope, "input_state_changed").await;
        }
    }

    async fn establishment_observed(
        &self,
        context: &Context,
        notices: &mut broadcast::Receiver<Arc<Notice>>,
    ) -> Result<bool, sqlx::Error> {
        let command = self.start_id();
        let scope = Scope::Conversation {
            id: self.conversation,
        }
        .key();
        loop {
            if context
                .registry
                .native_input_data(self.control.command_scope())
                != Some(self.data_key)
            {
                return Ok(false);
            }
            // Оба журнала могут зафиксироваться в любом порядке. Сигнал не
            // удостоверяет запуск: все пины заново проверит транзакция ввода.
            let (stored, running, failed): (bool, bool, bool) = sqlx::query_as(
                "select count(*) filter (where fact='stored')=1,
                        count(*) filter (where fact='running')=1,
                        count(*) filter (where fact in ('unissued','rejected','disputed'))>0
                   from go_native_journal_facts where command_id=$1",
            )
            .bind(command)
            .fetch_one(&context.pool)
            .await?;
            if failed || (stored && running) {
                return Ok(!failed);
            }
            wait_for_notice(notices, &scope, START_NOTICE).await;
        }
    }

    async fn accept(&self, context: &Context) -> Result<Handoff, NativeInputError> {
        let scope = self.control.scope();
        let data = || {
            context
                .registry
                .native_input_data(self.control.command_scope())
        };
        if data() != Some(self.data_key) {
            return Err(NativeInputError::Refused);
        }
        let mut tx = crate::db::begin(&context.pool).await?;
        crate::conversations::lock_owner(&mut tx, scope.owner).await?;
        let staged: Option<(String, i32)> = sqlx::query_as(
            "select brief,chain_depth from go_native_delegate_tasks
             where conversation_id=$1 and start_command_id=$2 and data_key=$3 and state='pending'
               and deadline>clock_timestamp()",
        )
        .bind(self.conversation)
        .bind(self.start_id())
        .bind(self.data_key)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((brief, chain_depth)) = staged else {
            return Err(NativeInputError::Refused);
        };
        let (text, origin, input_id, input_key) = match self.authority {
            OperationAuthority::DirectDelegate { sender, .. } => {
                let sender = access::caller_in_tx(&mut tx, scope.owner, sender)
                    .await
                    .map_err(|_| NativeInputError::Refused)?
                    .sender();
                (
                    origin::spawn_text(&sender, None, &brief),
                    origin::spawn_origin(&sender, chain_depth),
                    Uuid::now_v7(),
                    format!("native-delegate-input:{}", self.operation),
                )
            }
            OperationAuthority::Schedule { run, .. } => {
                let id = sqlx::query_scalar("select r.input_id from schedule_runs r
                       join schedules s on s.id=r.schedule_id and s.owner_id=r.owner_id
                     where r.id=$1 and r.owner_id=$2 and r.session_id=$3 and r.state='started'
                       and r.input_id is not null and s.revision=r.claimed_revision and s.prompt=$4")
                    .bind(run).bind(scope.owner).bind(self.conversation).bind(&brief)
                    .fetch_optional(&mut *tx).await?.ok_or(NativeInputError::Refused)?;
                (
                    brief,
                    json!({"kind":"schedule","chain_depth":0}),
                    id,
                    format!("scheduled-input:{run}"),
                )
            }
            OperationAuthority::DirectOwner { .. } => return Err(NativeInputError::Refused),
        };
        let content = [ContentBlock::Text { text }];
        let binding = start_binding(&self.frame).ok_or(NativeInputError::Refused)?;
        let execution = self
            .frame
            .execution_id
            .parse()
            .map_err(|_| NativeInputError::Refused)?;
        let req = NativeInputRequest {
            owner: scope.owner,
            conversation: self.conversation,
            execution,
            execution_generation: 1,
            binding: &binding,
            operation_id: Uuid::now_v7(),
            command_id: Uuid::now_v7(),
            input_id,
            idempotency_key: &input_key,
            content: &content,
            received_at: Utc::now(),
            correlation_id: self.operation,
            origin: Some(&origin),
            authority: self.authority,
        };
        let command = validate_request(self.control, &req)?;
        let hash = idempotency::request_hash(
            OPERATION,
            &json!({
                (if matches!(self.authority,OperationAuthority::Schedule{..}) {"schedule_run"} else {"native_delegate_spawn"}): self.operation,
                "conversation_id": self.conversation,
                "content": content,
                "origin": origin,
            }),
        );
        let result = submit_native_input_inner(
            &mut tx,
            &context.registry,
            self.control,
            &req,
            &command,
            &hash,
            &context.limits,
        )
        .await?;
        if result.replayed || result.submitted.input_seq != 1 {
            return Err(NativeInputError::Refused);
        }
        let moved = sqlx::query(
            "update go_native_delegate_tasks set state='input',brief=null,input_id=$2
             where conversation_id=$1 and state='pending' and deadline>clock_timestamp()",
        )
        .bind(self.conversation)
        .bind(result.submitted.input_id)
        .execute(&mut *tx)
        .await?;
        if moved.rows_affected() != 1 {
            return Err(NativeInputError::Refused);
        }
        let key = OperationKey {
            conversation: self.conversation,
            operation_id: req.operation_id,
            command: &command,
        };
        let (binding, deadline) = load_persisted_input_probe_binding_in_tx(
            &mut tx,
            &context.registry,
            self.control,
            key,
            &context.limits,
        )
        .await?
        .ok_or(NativeInputError::Refused)?;
        if data() != Some(self.data_key) || context.shutdown.is_cancelled() {
            return Err(NativeInputError::Refused);
        }
        tx.commit().await?;
        Ok(Handoff {
            control: self.control,
            data_key: self.data_key,
            binding,
            deadline,
        })
    }
}

// Уведомление ускоряет проверку, но потеря сигнала не теряет уже
// зафиксированный факт. Чтение ограничено сроком исходной попытки.
async fn wait_for_notice(notices: &mut broadcast::Receiver<Arc<Notice>>, scope: &str, kind: &str) {
    tokio::select! {
        _ = tokio::time::sleep(CHECK_INTERVAL) => {}
        _ = async {
            loop {
                match notices.recv().await {
                    Ok(notice) if (notice.scope == scope && notice.kind == kind)
                        || notice.scope == "*" => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        } => {}
    }
}
