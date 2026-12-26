pub mod control;
pub mod dispatch;
pub mod receipts;
pub mod repeated_failure;
pub mod submit;

pub use submit::{
    ContentBlock, LimitKind, QUEUE_LIMIT, SubmitError, SubmitInput, SubmittedInput,
    submit_forwarded_message_input_in_tx, submit_input, submit_input_in_tx,
    submit_service_note_in_tx,
};

use sqlx::{PgConnection, types::Json};
use uuid::Uuid;

use crate::events::{self, NewEvent, Scope};
use crate::model::{HoldReason, PauseReason, RunSlot, RunSlotView};
use serde_json::json;

/// Слот очереди в том виде, в каком его видит клиент: с командой занявшего его ввода.
pub(crate) async fn run_slot_view(
    conn: &mut PgConnection,
    slot: &RunSlot,
) -> Result<RunSlotView, sqlx::Error> {
    let command_id = match slot {
        RunSlot::Free => None,
        RunSlot::Dispatching { input_id, .. } | RunSlot::Running { input_id } => {
            sqlx::query_scalar("select command_id from inputs where id = $1")
                .bind(input_id)
                .fetch_optional(&mut *conn)
                .await?
        }
    };
    Ok(RunSlotView::new(slot, command_id))
}

#[derive(sqlx::FromRow)]
pub(crate) struct LockedQueue {
    pub(crate) conversation_id: Uuid,
    pub(crate) closed: bool,
    pub(crate) pause_reasons: Json<Vec<PauseReason>>,
    /// Пропущенная запись журнала удерживает общую ошибку и после смены исполнения.
    pub(crate) journal_fatal_pause: bool,
    pub(crate) hold_reasons: Json<Vec<HoldReason>>,
    /// Серия одинаковых отказов: подпись, сколько подряд и какой конец хода её
    /// выставил. Живёт здесь, потому что приём конца хода уже держит очередь.
    pub(crate) failure_signature: Option<String>,
    pub(crate) failure_count: i32,
    pub(crate) failure_run_command: Option<Uuid>,
    pub(crate) failure_finish_count: i32,
    pub(crate) failure_finish_ms: i64,
    run_slot: String,
    run_slot_input_id: Option<Uuid>,
    run_slot_attempt: Option<i32>,
}

impl LockedQueue {
    pub(crate) fn slot(&self) -> Result<RunSlot, sqlx::Error> {
        RunSlot::from_columns(
            &self.run_slot,
            self.run_slot_input_id,
            self.run_slot_attempt,
        )
        .map_err(|error| sqlx::Error::Decode(Box::new(error)))
    }

    pub(crate) async fn save(
        &mut self,
        conn: &mut PgConnection,
        slot: &RunSlot,
        execution_id: Option<Uuid>,
        correlation_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        if *slot == RunSlot::Free {
            self.hold_reasons
                .0
                .retain(|reason| *reason != HoldReason::RunInProgress);
        }
        let (name, input_id, attempt) = slot.to_columns();
        let revisions: Option<(String, String)> = sqlx::query_as(
            "update queue_state set pause_reasons = $2, hold_reasons = $3,
                    run_slot = $4, run_slot_input_id = $5, run_slot_attempt = $6,
                    run_slot_since = case
                        when (run_slot, run_slot_input_id, run_slot_attempt)
                            is distinct from ($4::text, $5::uuid, $6::integer)
                        then clock_timestamp()
                        else run_slot_since
                    end
             where conversation_id = $1
               and (pause_reasons, hold_reasons, run_slot, run_slot_input_id, run_slot_attempt)
                   is distinct from ($2::jsonb, $3::jsonb, $4::text, $5::uuid, $6::integer)
             returning auto_resume_arm_revision::text, auto_resume_cancel_revision::text",
        )
        .bind(self.conversation_id)
        .bind(&self.pause_reasons)
        .bind(&self.hold_reasons)
        .bind(name)
        .bind(input_id)
        .bind(attempt)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(revisions) = revisions {
            self.publish(conn, slot, revisions, execution_id, correlation_id)
                .await?;
        }
        Ok(())
    }

    /// Новая метка меняет вид очереди без записи в queue_state и смены ревизий.
    pub(crate) async fn publish_marker_change(
        &self,
        conn: &mut PgConnection,
        execution_id: Uuid,
        correlation_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        let revisions = sqlx::query_as(
            "select auto_resume_arm_revision::text, auto_resume_cancel_revision::text
             from queue_state where conversation_id = $1",
        )
        .bind(self.conversation_id)
        .fetch_one(&mut *conn)
        .await?;
        self.publish(
            conn,
            &self.slot()?,
            revisions,
            Some(execution_id),
            correlation_id,
        )
        .await
    }

    pub(crate) async fn publish(
        &self,
        conn: &mut PgConnection,
        slot: &RunSlot,
        (arm_revision, cancel_revision): (String, String),
        execution_id: Option<Uuid>,
        correlation_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        let slot = run_slot_view(&mut *conn, slot).await?;
        let manual_pi_pauses = crate::quota_lifecycle::manual_pi_pause_views_in_tx(
            &mut *conn,
            self.conversation_id,
            &self.pause_reasons.0,
        )
        .await?;
        events::append(
            conn,
            NewEvent {
                scope: Scope::Conversation {
                    id: self.conversation_id,
                },
                kind: "queue_state_changed",
                conversation_id: Some(self.conversation_id),
                execution_id,
                payload: json!({
                    "pause_reasons": self.pause_reasons.0,
                    "manual_pi_pauses": manual_pi_pauses,
                    "hold_reasons": self.hold_reasons.0,
                    "run_slot": slot,
                    "auto_resume_arm_revision": arm_revision,
                    "auto_resume_cancel_revision": cancel_revision,
                }),
                correlation_id,
            },
        )
        .await?;
        Ok(())
    }
}
