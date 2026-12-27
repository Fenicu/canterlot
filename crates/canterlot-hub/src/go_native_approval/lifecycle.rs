//! Тестовая заглушка недостающей границы жизненного цикла нативного ввода Go.

use canterlot_proto::worker::v1::GoNativeExecutionBinding;
use chrono::{DateTime, Utc};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::authority::OperationAuthority;
use super::reservation::OperationKey;
use super::{ApprovalError, ExecutionControl};
use crate::config::LimitsConfig;
use crate::delivery::submit::{ContentBlock, SubmittedInput};
use crate::session::Registry;

#[derive(Debug, thiserror::Error)]
pub enum NativeInputError {
    #[error("invalid native input: {0}")]
    Invalid(&'static str),
    #[error("idempotency conflict")]
    Conflict,
    #[error("native input refused")]
    Refused,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Approval(#[from] ApprovalError),
    #[error(transparent)]
    Reservation(#[from] super::reservation::ReservationError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeInputOutcome {
    pub submitted: SubmittedInput,
    pub replayed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeIssueOutcome {
    Issued,
    AlreadyIssued,
}

#[derive(Clone, Debug)]
pub struct NativeInputRequest<'a> {
    pub owner: Uuid,
    pub conversation: Uuid,
    pub execution: Uuid,
    pub execution_generation: i64,
    pub binding: &'a GoNativeExecutionBinding,
    pub operation_id: Uuid,
    pub command_id: Uuid,
    pub input_id: Uuid,
    pub idempotency_key: &'a str,
    pub content: &'a [ContentBlock],
    pub received_at: DateTime<Utc>,
    pub correlation_id: Uuid,
    pub origin: Option<&'a serde_json::Value>,
    pub authority: OperationAuthority,
}

#[cfg(any(test, feature = "testkit"))]
pub async fn submit_native_input_in_tx(
    _tx: &mut Transaction<'_, Postgres>,
    _registry: &Registry,
    _control: ExecutionControl,
    _req: &NativeInputRequest<'_>,
    _limits: &LimitsConfig,
) -> Result<NativeInputOutcome, NativeInputError> {
    Err(NativeInputError::Refused)
}

#[cfg(any(test, feature = "testkit"))]
pub async fn materialize_native_input_issue_in_tx(
    _tx: &mut Transaction<'_, Postgres>,
    _registry: &Registry,
    _control: ExecutionControl,
    _key: OperationKey<'_>,
    _issuance_id: Uuid,
    _limits: &LimitsConfig,
) -> Result<Option<NativeIssueOutcome>, NativeInputError> {
    Ok(None)
}
