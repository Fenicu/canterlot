//! Внутренняя граница явного решения владельца для нативного профиля Go.
//!
//! Модуль только называет проверенную пару «нативный профиль — источник опроса»
//! и хранит решение владельца. Он не запускает профиль, не опрашивает провайдера,
//! не меняет права, тарификацию, старый канал и расписание.

use sqlx::PgPool;
use uuid::Uuid;

use crate::session::Registry;

/// Точная живая область владельца: машина, управляющее соединение и поколение
/// восстановления установки.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scope {
    pub owner: Uuid,
    pub machine: Uuid,
    pub control: Uuid,
    pub restore: Uuid,
}

/// Непрозрачный снимок точной пары, представленной владельцу для решения.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preview {
    scope: Scope,
    harness: String,
    profile: String,
    native_profile_id: Uuid,
    native_revision: Uuid,
    usage_source: String,
    source_profile_id: Uuid,
    source_binding_revision: Uuid,
    account_revision: i64,
    pair_generation: i64,
}

/// Подтверждённое решение с последней начатой попыткой опроса как нижней
/// границей для последующей свежести.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalReceipt {
    pub request_id: Uuid,
    pub attempt_floor: u64,
}

/// Итог точного решения владельца.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Applied(ApprovalReceipt),
    Replay(ApprovalReceipt),
    Rejected,
}

/// Допуск пары для последующих этапов. `Fresh` зарезервирован для #285 и в этой
/// границе не возвращается.
#[derive(Debug, PartialEq, Eq)]
pub enum Eligibility {
    Unapproved,
    AwaitingFreshPoll(ApprovalReceipt),
    Fresh(ApprovalReceipt),
}

/// Ошибка внутренней границы: только сбой чтения или записи базы.
#[derive(Debug, thiserror::Error)]
pub enum ApprovalError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// Представить живую готовую пару для явного решения владельца.
pub async fn preview(
    _pool: &PgPool,
    _registry: &Registry,
    _scope: Scope,
    _profile: &str,
) -> Result<Option<Preview>, ApprovalError> {
    Ok(None)
}

/// Зафиксировать явное решение владельца по представленной паре.
pub async fn confirm(
    _pool: &PgPool,
    _registry: &Registry,
    _owner: Uuid,
    _preview: &Preview,
    _request_id: Uuid,
) -> Result<Outcome, ApprovalError> {
    Ok(Outcome::Rejected)
}

/// Прочитать текущий допуск пары без побочных действий.
pub async fn eligibility(
    _pool: &PgPool,
    _registry: &Registry,
    _scope: Scope,
    _profile: &str,
) -> Result<Eligibility, ApprovalError> {
    Ok(Eligibility::Unapproved)
}

/// Отозвать решения и устаревшие предпросмотры затронутой пары.
pub async fn disable(
    _pool: &PgPool,
    _registry: &Registry,
    _scope: Scope,
    _profile: &str,
) -> Result<bool, ApprovalError> {
    Ok(false)
}
