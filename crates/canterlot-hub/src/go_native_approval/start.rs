use canterlot_proto::release::ReleaseGates;
use sqlx::PgPool;
use uuid::Uuid;

use super::Scope;
use crate::{config::LimitsConfig, session::Registry};

pub struct NativeStartRequest<'a> {
    pub scope: Scope,
    pub operation_id: Uuid,
    pub approval_request_id: Uuid,
    pub profile: &'a str,
    pub harness: &'a str,
    pub model: &'a str,
    pub effort: &'a str,
    pub permission_mode: &'a str,
    pub workdir: &'a str,
}

pub struct NativeStartTicket {
    pub conversation: Uuid,
    pub execution: Uuid,
    pub command: Uuid,
}

impl NativeStartTicket {
    pub fn enqueue(self) -> Result<(), crate::session::NativeCommandEnqueueError> {
        Err(crate::session::NativeCommandEnqueueError::Unauthorized)
    }
}

pub async fn reserve(
    _pool: &PgPool,
    _registry: &Registry,
    _release: ReleaseGates,
    _request: &NativeStartRequest<'_>,
    _limits: &LimitsConfig,
) -> Result<Option<NativeStartTicket>, super::ApprovalError> {
    Ok(None)
}
