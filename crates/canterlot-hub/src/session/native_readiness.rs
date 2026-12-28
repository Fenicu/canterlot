//! Одноразовая проба и выдача сохранённого нативного ввода.

use super::*;
use crate::config::LimitsConfig;
use crate::go_native_approval::lifecycle::grant::{
    GrantProbe, NativeInputGrantBinding, issue_native_input_grant_in_tx,
    validate_native_input_grant_enqueue_in_tx,
};
use crate::go_native_approval::reservation::OperationKey;
use crate::go_native_approval::{ApprovalError, ExecutionControl};
use canterlot_proto::{
    go_native_input_readiness::{
        CAPABILITY_GO_NATIVE_INPUT_READY_V1, valid_control_delivery, valid_probe, valid_reply,
    },
    worker::v1::{
        Command, GoNativeInputDelivery, GoNativeInputProbe, GoNativeInputReadinessReply,
        GoNativeInputReadinessStatus as Status, command,
    },
};
use sqlx::PgPool;
use tokio::time::{Instant, timeout_at};

#[cfg(feature = "testkit")]
pub(crate) mod observation;

const MAX_PROBES: usize = 16;
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ReadinessTarget {
    pub scope: NativeCommandScope,
    pub conversation: Uuid,
    pub operation: Uuid,
    pub execution: Uuid,
    pub generation: u64,
    pub command: Uuid,
    pub attempt: u32,
}

#[cfg(feature = "testkit")]
use canterlot_proto::go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1 as PROOF;

#[cfg(feature = "testkit")]
use canterlot_proto::worker::v1::{Accepted, JournalCursor};

#[cfg(feature = "testkit")]
pub(crate) struct ProofHello {
    cj: String,
    boot: String,
    cj_open: Option<u64>,
    cursors: HashMap<String, JournalCursor>,
}

#[cfg(feature = "testkit")]
pub(super) struct ProofControl {
    hello: Option<ProofHello>,
    data_key: Option<Uuid>,
    offered: Vec<String>,
    accepted: Vec<String>,
}

#[cfg(feature = "testkit")]
impl ProofControl {
    // Только первая пара потоков. Замена Data сбрасывает билеты и не может
    // дополнить исходное свидетельство даже до следующей пробы.
    pub(super) fn pair_data(&mut self, key: Uuid, data: Option<ProofHello>) {
        let Some(mut control) = self.hello.take() else {
            return;
        };
        let Some(data) = data else { return };
        if data.cj != control.cj || data.boot != control.boot {
            return;
        }
        for (id, cursor) in data.cursors {
            if let Some(old) = control.cursors.get(&id)
                && (cursor.last_seq < old.last_seq
                    || cursor.acked_seq_known_to_worker < old.acked_seq_known_to_worker
                    || cursor.first_stored_seq < old.first_stored_seq)
            {
                return;
            }
            control.cursors.insert(id, cursor);
        }
        // Начальная проверка целого хвоста CJ может предшествовать
        // восстановлению. Она не заменяет курсор даже при совпадении номера.
        if let Some(open) = control.cj_open
            && control
                .cursors
                .get(&control.cj)
                .is_none_or(|c| c.last_seq < open)
        {
            return;
        }
        self.hello = Some(control);
        self.data_key = Some(key);
    }
}

impl Registry {
    pub(crate) fn proof_negotiated(&self, scope: NativeCommandScope) -> bool {
        self.entries
            .lock()
            .expect("session registry lock")
            .get(&scope.machine)
            .is_some_and(|entry| entry.key == scope.incarnation && proof_supported(entry))
    }

    #[cfg(feature = "testkit")]
    pub(crate) fn proof_hello(hello: &Hello, accepted: &Accepted) -> Option<ProofHello> {
        use canterlot_proto::go_native_input_reconcile::hub::hello_consistent;
        if !accepted.capabilities.iter().any(|s| s == PROOF) {
            return None;
        }
        let committed: HashMap<_, _> = accepted
            .committed
            .iter()
            .map(|c| (c.journal_id.as_str(), c.committed_seq))
            .collect();
        let mut cursors = HashMap::new();
        for cursor in &hello.cursors {
            let seq = *committed.get(cursor.journal_id.as_str())?;
            if !hello_consistent(cursor, seq)
                || cursors
                    .insert(cursor.journal_id.clone(), cursor.clone())
                    .is_some()
            {
                return None;
            }
        }
        let cj_open = match hello.truncated.as_slice() {
            [] => None,
            [cut] if hello.data_incarnation.is_none() && cut.journal_id == hello.cj_journal_id => {
                Some(cut.last_intact_seq)
            }
            _ => return None,
        };
        Some(ProofHello {
            cj_open,
            cj: hello.cj_journal_id.clone(),
            boot: hello.boot_id.clone(),
            cursors,
        })
    }

    #[cfg(feature = "testkit")]
    pub(crate) fn remember_proof_control(
        &self,
        lease: &ControlLease,
        hello: &Hello,
        accepted: &Accepted,
    ) {
        let snapshot = Self::proof_hello(hello, accepted);
        self.with_current_control(lease, |entry| {
            if entry.capabilities.iter().any(|s| s == PROOF) {
                entry.proof_control = Some(ProofControl {
                    hello: snapshot,
                    data_key: None,
                    offered: hello.optional_capabilities.clone(),
                    accepted: entry.capabilities.clone(),
                });
            }
        });
    }
}

fn proof_supported(_entry: &SessionEntry) -> bool {
    #[cfg(feature = "testkit")]
    {
        _entry.proof_control.as_ref().is_some_and(|control| {
            control.accepted == _entry.capabilities
                && [
                    CAPABILITY_GO_NATIVE_EXECUTION_V1,
                    CAPABILITY_GO_NATIVE_INPUT_READY_V1,
                    PROOF,
                ]
                .iter()
                .all(|&cap| {
                    control.offered.iter().any(|s| s == cap)
                        && control.accepted.iter().any(|s| s == cap)
                })
        })
    }
    #[cfg(not(feature = "testkit"))]
    false
}

pub(super) struct ProbeSlot {
    #[cfg(feature = "testkit")]
    release: ReleaseGates,
    proof_ready: Option<GoNativeInputReadinessReply>,
    target: ReadinessTarget,
    wire: GoNativeInputProbe,
    data_key: Uuid,
    deadline: Instant,
    original: Option<Vec<u8>>,
    phase: Phase,
    persisted: Option<NativeInputGrantBinding>,
    queue_commit: Option<oneshot::Receiver<()>>,
}

enum Phase {
    Pending {
        reply: oneshot::Sender<Result<(Uuid, bool), ProbeEnded>>,
        sent: bool,
    },
    Ready(Uuid),
    Queued(Uuid),
    Attempted(Uuid),
    #[cfg(feature = "testkit")]
    Observing(observation::Waiter),
}

#[doc(hidden)]
#[derive(Debug, PartialEq, Eq)]
pub enum ProbeEnded {
    Busy,
    Stale,
    Invalidated,
    Deadline,
}

struct QueueWake(Option<std::task::Waker>);

impl Drop for QueueWake {
    fn drop(&mut self) {
        if let Some(waker) = self.0.take() {
            waker.wake();
        }
    }
}

struct ProbeGuard {
    registry: Registry,
    target: ReadinessTarget,
    request: String,
    credential: Vec<u8>,
    persisted: Option<NativeInputGrantBinding>,
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        self.remove(false);
    }
}

impl ProbeGuard {
    fn remove(&self, cancel: bool) {
        let scope = self.target.scope;
        let mut entries = self.registry.entries.lock().expect("session registry lock");
        if let Some(entry) = entries
            .get_mut(&scope.machine)
            .filter(|e| e.key == scope.incarnation)
            && entry
                .readiness
                .get(&self.target.execution)
                .is_some_and(|slot| {
                    slot.target == self.target
                        && slot.wire.request_id == self.request
                        && (matches!(slot.phase, Phase::Pending { .. } | Phase::Ready(_))
                            || (cancel && matches!(slot.phase, Phase::Queued(_))))
                })
        {
            entry.readiness.remove(&self.target.execution);
        }
    }
}

#[doc(hidden)]
pub struct PendingReadinessProbe {
    guard: ProbeGuard,
    reply: oneshot::Receiver<Result<(Uuid, bool), ProbeEnded>>,
    deadline: Instant,
}

impl PendingReadinessProbe {
    pub fn request_id(&self) -> &str {
        &self.guard.request
    }

    pub async fn wait(self) -> Result<ReadyReadinessTicket, ProbeEnded> {
        let (offer, proof) = timeout_at(self.deadline, self.reply)
            .await
            .map_err(|_| ProbeEnded::Deadline)?
            .map_err(|_| ProbeEnded::Invalidated)??;
        let ticket = ReadyReadinessTicket {
            guard: self.guard,
            offer,
            proof,
        };
        if !ticket.is_current() {
            return Err(ProbeEnded::Invalidated);
        }
        Ok(ticket)
    }
}

/// Ошибка выдачи сохранённого ввода.
#[doc(hidden)]
#[derive(Debug, thiserror::Error)]
pub enum NativeGrantError {
    #[error("persisted input grant required")]
    NotPersisted,
    #[error("input grant already issued")]
    AlreadyIssued,
    #[error("input grant refused")]
    Refused,
    #[error("input grant scope is stale")]
    StaleScope,
    #[error("input grant target is invalid")]
    InvalidTarget,
    #[error("input grant commit acknowledgement is ambiguous")]
    Ambiguous,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Approval(#[from] ApprovalError),
    #[error(transparent)]
    Input(#[from] crate::go_native_approval::lifecycle::NativeInputError),
    #[error(transparent)]
    Enqueue(#[from] NativeCommandEnqueueError),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IssueCommitMode {
    Normal,
    #[cfg(any(test, feature = "testkit"))]
    RollbackForTest,
    #[cfg(any(test, feature = "testkit"))]
    LostAckForTest,
}

/// Ожидание пробы сохранённого ввода; сам билет остаётся привязан к точной
/// сохранённой команде и её области.
#[doc(hidden)]
pub struct PendingPersistedInputProbe {
    pending: PendingReadinessProbe,
    binding: NativeInputGrantBinding,
}

impl PendingPersistedInputProbe {
    pub fn request_id(&self) -> &str {
        self.pending.request_id()
    }

    pub async fn wait(self) -> Result<PersistedInputReadinessTicket, ProbeEnded> {
        let binding = self.binding;
        let ticket = self.pending.wait().await?;
        if ticket.guard.persisted.as_ref() != Some(&binding) {
            return Err(ProbeEnded::Invalidated);
        }
        Ok(PersistedInputReadinessTicket { ticket, binding })
    }
}

impl std::fmt::Debug for PendingPersistedInputProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingPersistedInputProbe")
            .field("request_id", &self.request_id())
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for PersistedInputReadinessTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistedInputReadinessTicket")
            .field("current", &self.ticket.is_current())
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for PersistedInputGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistedInputGrant")
            .field("issuance_id", &self.issuance_id)
            .finish_non_exhaustive()
    }
}

/// Готовый билет сохранённого ввода. У него нет низкоуровневого enqueue:
/// единственный путь — исходная выдача, затем постановка в приватную очередь.
#[doc(hidden)]
pub struct PersistedInputReadinessTicket {
    ticket: ReadyReadinessTicket,
    binding: NativeInputGrantBinding,
}

impl PersistedInputReadinessTicket {
    #[cfg(any(test, feature = "testkit"))]
    pub fn is_current(&self) -> bool {
        self.ticket.is_current()
    }

    #[cfg(any(test, feature = "testkit"))]
    pub fn cancel(&self) {
        self.ticket.cancel();
    }

    pub async fn issue(
        self,
        pool: &PgPool,
        control: ExecutionControl,
        limits: &LimitsConfig,
    ) -> Result<PersistedInputGrant, NativeGrantError> {
        self.issue_with_mode(pool, control, limits, IssueCommitMode::Normal)
            .await
    }

    #[doc(hidden)]
    #[cfg(any(test, feature = "testkit"))]
    pub async fn test_rollback_issue(
        self,
        pool: &PgPool,
        control: ExecutionControl,
        limits: &LimitsConfig,
    ) -> Result<(), NativeGrantError> {
        self.issue_with_mode(pool, control, limits, IssueCommitMode::RollbackForTest)
            .await
            .map(|_| ())
    }

    #[doc(hidden)]
    #[cfg(any(test, feature = "testkit"))]
    pub async fn test_lost_ack_issue(
        self,
        pool: &PgPool,
        control: ExecutionControl,
        limits: &LimitsConfig,
    ) -> Result<(), NativeGrantError> {
        self.issue_with_mode(pool, control, limits, IssueCommitMode::LostAckForTest)
            .await
            .map(|_| ())
    }

    async fn issue_with_mode(
        self,
        pool: &PgPool,
        control: ExecutionControl,
        limits: &LimitsConfig,
        mode: IssueCommitMode,
    ) -> Result<PersistedInputGrant, NativeGrantError> {
        let Self { ticket, binding } = self;
        if ticket.guard.persisted.as_ref() != Some(&binding) {
            return Err(NativeGrantError::NotPersisted);
        }
        if !ticket.persisted_ready_for_scope(&binding) {
            return Err(NativeGrantError::StaleScope);
        }
        let Some(command) = binding.decode_command() else {
            return Err(NativeGrantError::InvalidTarget);
        };
        let issuance_id = ticket.offer;
        if issuance_id.is_nil() {
            return Err(NativeGrantError::InvalidTarget);
        }
        let registry = ticket.guard.registry.clone();
        let key = OperationKey {
            conversation: binding.conversation,
            operation_id: binding.operation,
            command: &command,
        };
        let mut tx = crate::db::begin(pool).await?;
        let outcome = issue_native_input_grant_in_tx(
            &mut tx, &registry, control, key, &binding, &ticket, limits,
        )
        .await;
        match outcome {
            Ok(Some((
                crate::go_native_approval::lifecycle::NativeIssueOutcome::Issued,
                deadline,
            ))) => {
                // Решение A принимаем под замком реестра, до запроса COMMIT.
                if !ticket.persisted_ready_until(&binding, Some(deadline)) {
                    let _ = tx.rollback().await;
                    return Err(NativeGrantError::StaleScope);
                }
                match mode {
                    #[cfg(any(test, feature = "testkit"))]
                    IssueCommitMode::RollbackForTest => {
                        tx.rollback().await?;
                        Err(NativeGrantError::Refused)
                    }
                    #[cfg(any(test, feature = "testkit"))]
                    IssueCommitMode::LostAckForTest => {
                        let _ = tx.commit().await;
                        Err(NativeGrantError::Ambiguous)
                    }
                    IssueCommitMode::Normal => match tx.commit().await {
                        Ok(()) => Ok(PersistedInputGrant {
                            ticket,
                            binding,
                            issuance_id,
                        }),
                        Err(_) => Err(NativeGrantError::Ambiguous),
                    },
                }
            }
            Ok(Some((
                crate::go_native_approval::lifecycle::NativeIssueOutcome::AlreadyIssued,
                _,
            ))) => {
                let _ = tx.rollback().await;
                Err(NativeGrantError::AlreadyIssued)
            }
            Ok(None) => {
                let _ = tx.rollback().await;
                Err(NativeGrantError::Refused)
            }
            Err(error) => {
                let _ = tx.rollback().await;
                Err(error.into())
            }
        }
    }
}

/// Единственный владелец права постановки после положительного Issued.
#[doc(hidden)]
pub struct PersistedInputGrant {
    ticket: ReadyReadinessTicket,
    binding: NativeInputGrantBinding,
    issuance_id: Uuid,
}

struct PreparedFrame {
    _ticket: ReadyReadinessTicket,
    wake: QueueWake,
    tx: sqlx::Transaction<'static, sqlx::Postgres>,
    commit: oneshot::Sender<()>,
}

impl PersistedInputGrant {
    #[cfg(any(test, feature = "testkit"))]
    pub fn issuance_id(&self) -> Uuid {
        self.issuance_id
    }

    #[cfg(any(test, feature = "testkit"))]
    pub fn is_current(&self) -> bool {
        self.ticket.persisted_ready_for_scope(&self.binding)
    }

    #[cfg(any(test, feature = "testkit"))]
    pub fn cancel(&self) {
        self.ticket.cancel();
    }

    pub async fn enqueue(
        self,
        pool: &PgPool,
        control: ExecutionControl,
        limits: &LimitsConfig,
    ) -> Result<(), NativeGrantError> {
        let frame = self.prepare_private_frame(pool, control, limits).await?;
        frame
            .tx
            .commit()
            .await
            .map_err(|_| NativeGrantError::Ambiguous)?;
        let _ = frame.commit.send(());
        drop(frame.wake);
        Ok(())
    }

    /// Реальный путь B с откатом после постановки приватного кадра. Замки
    /// снимаются откатом, а явное пробуждение Control отложено до drop(wake).
    /// Это не барьер: Control может проснуться и от другого события очереди.
    #[doc(hidden)]
    #[cfg(any(test, feature = "testkit"))]
    pub async fn test_rollback_enqueue_after_private<F>(
        self,
        pool: &PgPool,
        control: ExecutionControl,
        limits: &LimitsConfig,
        after_rollback: F,
    ) -> Result<(), NativeGrantError>
    where
        F: std::future::Future<Output = ()>,
    {
        let frame = self.prepare_private_frame(pool, control, limits).await?;
        frame.tx.rollback().await?;
        after_rollback.await;
        let _ = frame.commit.send(());
        drop(frame.wake);
        Err(NativeGrantError::Refused)
    }

    async fn prepare_private_frame(
        self,
        pool: &PgPool,
        control: ExecutionControl,
        limits: &LimitsConfig,
    ) -> Result<PreparedFrame, NativeGrantError> {
        let Self {
            ticket,
            binding,
            issuance_id,
        } = self;
        let Some(probe) = ticket.persisted_probe(&binding) else {
            return Err(NativeGrantError::StaleScope);
        };
        let Some(command) = binding.decode_command() else {
            return Err(NativeGrantError::InvalidTarget);
        };
        let registry = ticket.guard.registry.clone();
        let key = OperationKey {
            conversation: binding.conversation,
            operation_id: binding.operation,
            command: &command,
        };
        let mut tx = crate::db::begin(pool).await?;
        let deadline = match validate_native_input_grant_enqueue_in_tx(
            &mut tx, &registry, control, key, &binding, probe, limits,
        )
        .await
        {
            Ok(Some(deadline)) => deadline,
            Ok(None) => {
                let _ = tx.rollback().await;
                return Err(NativeGrantError::Refused);
            }
            Err(error) => {
                let _ = tx.rollback().await;
                return Err(error.into());
            }
        };
        let (commit, receipt) = oneshot::channel();
        let waiter = match ticket.enqueue_persisted_locked(&binding, issuance_id, deadline, receipt)
        {
            Ok(waiter) => waiter,
            Err(error) => {
                let _ = tx.rollback().await;
                return Err(error.into());
            }
        };
        Ok(PreparedFrame {
            _ticket: ticket,
            wake: QueueWake(waiter),
            tx,
            commit,
        })
    }
}

/// Идентичность ответа остаётся отзывной, даже когда ожидающий её уже получил.
#[doc(hidden)]
pub struct ReadyReadinessTicket {
    proof: bool,
    guard: ProbeGuard,
    offer: Uuid,
}

impl ReadyReadinessTicket {
    /// У настоящего воркера предложение знает только получатель ответа.
    /// Собираем конверт внутри билета, сохраняя все проверки очереди.
    #[cfg(any(test, feature = "testkit"))]
    pub fn enqueue_test_input(
        &self,
        operation: Uuid,
        credential: &[u8],
        command: Command,
    ) -> Result<(), NativeCommandEnqueueError> {
        let target = self.guard.target;
        self.enqueue(
            operation,
            credential,
            GoNativeInputDelivery {
                correlation: Some(GoNativeInputProbe {
                    request_id: self.guard.request.clone(),
                    command_id: target.command.to_string(),
                    execution_id: target.execution.to_string(),
                    execution_generation: target.generation,
                    dispatch_attempt: target.attempt,
                }),
                offer_id: self.offer.to_string(),
                command: Some(command),
            },
        )
    }

    /// Отмена по точному запросу допустима и после помещения в очередь.
    #[cfg(any(test, feature = "testkit"))]
    pub fn cancel(&self) {
        self.guard.remove(true);
    }

    #[cfg(any(test, feature = "testkit"))]
    pub fn enqueue(
        &self,
        operation: Uuid,
        credential: &[u8],
        delivery: GoNativeInputDelivery,
    ) -> Result<(), NativeCommandEnqueueError> {
        use NativeCommandEnqueueError::{Closed, InvalidFrame, StaleScope, Unauthorized};
        let target = self.guard.target;
        let registry = &self.guard.registry;
        if operation != target.operation
            || !valid_control_delivery(&delivery)
            || delivery.offer_id != self.offer.to_string()
            || delivery
                .correlation
                .as_ref()
                .is_none_or(|wire| wire.request_id != self.guard.request)
        {
            return Err(InvalidFrame);
        }
        let bytes = delivery
            .command
            .as_ref()
            .expect("validated command")
            .encode_to_vec();
        let mut entries = registry.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&target.scope.machine).ok_or(StaleScope)?;
        if entry.credential != credential || !registry.readiness_current(entry, target.scope) {
            return Err(StaleScope);
        }
        let slot = entry.readiness.get(&target.execution).ok_or(StaleScope)?;
        if slot.persisted.is_some() {
            return Err(Unauthorized);
        }
        if slot.target != target
            || Some(&slot.wire) != delivery.correlation.as_ref()
            || !matches!(slot.phase, Phase::Ready(id) if id == self.offer)
            || entry
                .data
                .as_ref()
                .is_none_or(|(key, _)| *key != slot.data_key)
        {
            return Err(StaleScope);
        }
        if slot.original.as_ref() != Some(&bytes) {
            return Err(InvalidFrame);
        }
        if slot.deadline <= Instant::now() {
            return Err(StaleScope);
        }
        let frame = ControlDown {
            msg: Some(control_down::Msg::GoNativeInputDelivery(delivery)),
        };
        match native_queue::Queue::enqueue(
            entry,
            frame,
            slot.deadline,
            CommandFrameKind::TestTransport,
        ) {
            Ok(waiter) => {
                entry
                    .readiness
                    .get_mut(&target.execution)
                    .expect("current slot")
                    .phase = Phase::Queued(self.offer);
                drop(entries);
                if let Some(waiter) = waiter {
                    waiter.wake();
                }
                Ok(())
            }
            Err(error) => {
                if error == Closed {
                    entry.readiness.remove(&target.execution);
                }
                Err(error)
            }
        }
    }

    pub(crate) fn persisted_probe(&self, binding: &NativeInputGrantBinding) -> Option<GrantProbe> {
        if !self.persisted_ready_for_scope(binding) {
            return None;
        }
        Some(GrantProbe {
            issuance_id: self.offer,
            proof: self.proof,
            request_id: self.guard.request.parse().ok()?,
        })
    }

    fn persisted_ready_for_scope(&self, binding: &NativeInputGrantBinding) -> bool {
        self.persisted_ready_until(binding, None)
    }

    fn persisted_ready_until(
        &self,
        binding: &NativeInputGrantBinding,
        paid: Option<Instant>,
    ) -> bool {
        if self.guard.persisted.as_ref() != Some(binding) || self.offer.is_nil() || !binding.valid()
        {
            return false;
        }
        let target = self.guard.target;
        if target.scope != binding.scope
            || target.conversation != binding.conversation
            || target.operation != binding.operation
            || target.execution != binding.execution
            || target.generation != binding.execution_generation
            || target.command != binding.command_id
            || target.attempt != binding.attempt
        {
            return false;
        }
        let registry = &self.guard.registry;
        let mut entries = registry.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&binding.scope.machine) else {
            return false;
        };
        if entry.credential != self.guard.credential
            || !registry.readiness_current(entry, binding.scope)
        {
            return false;
        }
        let Some(slot) = entry.readiness.get(&target.execution) else {
            return false;
        };
        slot.target == target
            && slot.proof_ready.is_some() == self.proof
            && (!self.proof || proof_supported(entry))
            && valid_probe(&slot.wire)
            && slot.wire.request_id == self.guard.request
            && slot.wire.request_id != self.offer.to_string()
            && slot.wire.command_id == binding.command_id.to_string()
            && slot.wire.execution_id == binding.execution.to_string()
            && slot.wire.execution_generation == binding.execution_generation
            && slot.wire.dispatch_attempt == binding.attempt
            && slot.persisted.as_ref() == Some(binding)
            && slot.original.as_ref() == Some(&binding.command_bytes)
            && slot.deadline > Instant::now()
            && entry
                .data
                .as_ref()
                .is_some_and(|(key, _)| *key == slot.data_key)
            && matches!(slot.phase, Phase::Ready(offer) if offer == self.offer)
            && paid.is_none_or(|deadline| deadline > Instant::now())
    }

    fn enqueue_persisted_locked(
        &self,
        binding: &NativeInputGrantBinding,
        issuance_id: Uuid,
        paid_deadline: Instant,
        commit: oneshot::Receiver<()>,
    ) -> Result<Option<std::task::Waker>, NativeCommandEnqueueError> {
        use NativeCommandEnqueueError::{Closed, InvalidFrame, StaleScope, Unauthorized};
        let target = self.guard.target;
        if self.guard.persisted.as_ref() != Some(binding)
            || self.offer != issuance_id
            || issuance_id.is_nil()
            || !binding.valid()
        {
            return Err(Unauthorized);
        }
        if target.scope != binding.scope
            || target.conversation != binding.conversation
            || target.operation != binding.operation
            || target.execution != binding.execution
            || target.generation != binding.execution_generation
            || target.command != binding.command_id
            || target.attempt != binding.attempt
        {
            return Err(StaleScope);
        }
        let Some(command) = binding.decode_command() else {
            return Err(InvalidFrame);
        };
        let delivery = GoNativeInputDelivery {
            correlation: Some(GoNativeInputProbe {
                request_id: self.guard.request.clone(),
                command_id: target.command.to_string(),
                execution_id: target.execution.to_string(),
                execution_generation: target.generation,
                dispatch_attempt: target.attempt,
            }),
            offer_id: self.offer.to_string(),
            command: Some(command),
        };
        if !valid_control_delivery(&delivery) {
            return Err(InvalidFrame);
        }
        let bytes = delivery
            .command
            .as_ref()
            .expect("validated command")
            .encode_to_vec();
        if bytes != binding.command_bytes {
            return Err(InvalidFrame);
        }
        let registry = &self.guard.registry;
        let mut entries = registry.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&target.scope.machine).ok_or(StaleScope)?;
        if entry.credential != self.guard.credential
            || !registry.readiness_current(entry, binding.scope)
        {
            return Err(StaleScope);
        }
        let slot = entry.readiness.get(&target.execution).ok_or(StaleScope)?;
        if slot.target != target
            || Some(&slot.wire) != delivery.correlation.as_ref()
            || slot.proof_ready.is_some() != self.proof
            || (self.proof && !proof_supported(entry))
            || slot.persisted.as_ref() != Some(binding)
            || !matches!(slot.phase, Phase::Ready(id) if id == self.offer)
            || slot.original.as_ref() != Some(&bytes)
            || slot.deadline <= Instant::now()
            || entry
                .data
                .as_ref()
                .is_none_or(|(key, _)| *key != slot.data_key)
        {
            return Err(StaleScope);
        }
        let frame = ControlDown {
            msg: Some(control_down::Msg::GoNativeInputDelivery(delivery)),
        };
        match native_queue::Queue::enqueue(
            entry,
            frame,
            // Очередь сравнит срок уже под обоими замками.
            slot.deadline.min(paid_deadline),
            CommandFrameKind::PersistedGrant,
        ) {
            Ok(waiter) => {
                let slot = entry
                    .readiness
                    .get_mut(&target.execution)
                    .expect("current slot");
                slot.phase = Phase::Queued(self.offer);
                slot.queue_commit = Some(commit);
                Ok(waiter)
            }
            Err(error) => {
                if error == Closed {
                    entry.readiness.remove(&target.execution);
                }
                Err(error)
            }
        }
    }

    pub fn is_current(&self) -> bool {
        let target = self.guard.target;
        let registry = &self.guard.registry;
        let mut entries = registry.entries.lock().expect("session registry lock");
        let Some(entry) = entries.get_mut(&target.scope.machine) else {
            return false;
        };
        registry.readiness_current(entry, target.scope)
            && entry.readiness.get(&target.execution).is_some_and(|slot| {
                slot.target == target
                    && slot.wire.request_id == self.guard.request
                    && slot.deadline > Instant::now()
                    && entry
                        .data
                        .as_ref()
                        .is_some_and(|(key, _)| *key == slot.data_key)
                    && matches!(slot.phase, Phase::Ready(offer) if offer == self.offer)
            })
    }
}

impl Registry {
    fn readiness_current(&self, entry: &mut SessionEntry, scope: NativeCommandScope) -> bool {
        entry.key == scope.incarnation
            && entry.reconciled
            && [
                CAPABILITY_GO_NATIVE_EXECUTION_V1,
                CAPABILITY_GO_NATIVE_INPUT_READY_V1,
            ]
            .iter()
            .all(|cap| entry.capabilities.iter().any(|accepted| accepted == *cap))
            && entry.data.is_some()
            && self
                .current_native_catalog(entry, scope.owner, scope.connection, scope.restore)
                .is_some_and(|report| report.report_generation == scope.report_generation)
            && entry.availability == Availability::Available
    }

    pub(crate) fn native_input_data(&self, scope: NativeCommandScope) -> Option<Uuid> {
        let mut entries = self.entries.lock().expect("session registry lock");
        self.current_native_input_data(entries.get_mut(&scope.machine)?, scope)
    }

    // Пустой запуск и первый ввод требуют одну и ту же исходную пару потоков.
    // Проверяем её под тем же замком, что и постановку запуска в очередь.
    pub(super) fn current_native_input_data(
        &self,
        entry: &mut SessionEntry,
        scope: NativeCommandScope,
    ) -> Option<Uuid> {
        if entry.credential.is_empty() || !self.readiness_current(entry, scope) {
            return None;
        }
        Self::original_input_data(entry)
    }

    fn original_input_data(entry: &SessionEntry) -> Option<Uuid> {
        entry.control_acceptance?.data_incarnation?;
        let (key, cancel) = entry.data.as_ref()?;
        (Some(*key) == entry.first_data && !cancel.is_cancelled()).then_some(*key)
    }

    /// Снимок уже применённого отчёта воркера без подмены его содержимого.
    #[cfg(any(test, feature = "testkit"))]
    pub fn test_readiness_scope(
        &self,
        owner: Uuid,
        machine: Uuid,
        connection: Uuid,
        restore: Uuid,
    ) -> Option<(NativeCommandScope, GoNativeCatalog)> {
        let snapshot = self.native_catalog_snapshot(owner, machine, connection, restore)?;
        Some((
            NativeCommandScope {
                owner,
                machine,
                connection,
                restore,
                incarnation: snapshot.incarnation,
                report_generation: snapshot.report_generation,
            },
            snapshot.catalog,
        ))
    }

    /// Публикует пустой снимок синтетического сеанса через обычный путь отчёта.
    #[doc(hidden)]
    #[cfg(any(test, feature = "testkit"))]
    pub async fn publish_test_readiness_scope(
        &self,
        owner: Uuid,
        machine: Uuid,
        connection: Uuid,
        restore: Uuid,
    ) -> Option<NativeCommandScope> {
        let link = {
            let entries = self.entries.lock().expect("session registry lock");
            let entry = entries
                .get(&machine)
                .filter(|e| e.info.connection_id == connection)?;
            ReportLink {
                connection_id: connection,
                key: entry.key,
            }
        };
        let token = self.begin_report_apply(machine, link)?;
        let generation = self.set_report_scope(
            machine,
            link,
            Some(token),
            Vec::new(),
            ReportScopePublication {
                owner_id: owner,
                restore_generation: Some(restore),
                native_catalog: Some(canterlot_proto::go_native_catalog::empty_native_catalog()),
                effective_sources: Vec::new(),
            },
        ).await;
        self.finish_report_apply(machine, link, token);
        let report_generation = generation?;
        let finish = self
            .finish_report_scope_update_and_send(machine, link, report_generation, &[], Vec::new())
            .await;
        matches!(finish, SnapshotFinish::Sent(0)).then_some(NativeCommandScope {
            owner,
            machine,
            connection,
            restore,
            incarnation: link.key,
            report_generation,
        })
    }

    /// Допуск к пробе поступает из синтетической фикстуры теста.
    #[doc(hidden)]
    #[cfg(any(test, feature = "testkit"))]
    pub fn start_test_readiness_probe(
        &self,
        release: ReleaseGates,
        target: ReadinessTarget,
        credential: &[u8],
    ) -> Result<PendingReadinessProbe, NativeCommandEnqueueError> {
        self.start_probe(
            release,
            target,
            |entry| entry.credential == credential,
            None,
            None,
        )
    }

    /// Только синтетическая фикстура задаёт исходную команду до пробы.
    #[doc(hidden)]
    #[cfg(any(test, feature = "testkit"))]
    pub fn start_test_input_probe(
        &self,
        release: ReleaseGates,
        target: ReadinessTarget,
        credential: &[u8],
        original: &Command,
    ) -> Result<PendingReadinessProbe, NativeCommandEnqueueError> {
        self.start_probe(
            release,
            target,
            |entry| entry.credential == credential,
            Some(original),
            None,
        )
    }

    /// Тестовый вход интегрированного потребителя сохранённого ввода.
    #[cfg(any(test, feature = "testkit"))]
    pub(crate) fn start_persisted_input_probe(
        &self,
        release: ReleaseGates,
        binding: NativeInputGrantBinding,
        credential: &[u8],
        paid_deadline: Instant,
    ) -> Result<PendingPersistedInputProbe, NativeCommandEnqueueError> {
        self.start_bound_input_probe(
            release,
            binding,
            |entry| entry.credential == credential,
            paid_deadline,
        )
    }

    pub(crate) fn start_fixed_input_probe(
        &self,
        release: ReleaseGates,
        binding: NativeInputGrantBinding,
        data_key: Uuid,
        paid_deadline: Instant,
    ) -> Result<PendingPersistedInputProbe, NativeCommandEnqueueError> {
        self.start_bound_input_probe(
            release,
            binding,
            |entry| Self::original_input_data(entry) == Some(data_key),
            paid_deadline,
        )
    }

    fn start_bound_input_probe(
        &self,
        release: ReleaseGates,
        binding: NativeInputGrantBinding,
        link_matches: impl FnOnce(&SessionEntry) -> bool,
        paid_deadline: Instant,
    ) -> Result<PendingPersistedInputProbe, NativeCommandEnqueueError> {
        use NativeCommandEnqueueError::InvalidFrame;
        if !binding.valid() {
            return Err(InvalidFrame);
        }
        let target = ReadinessTarget {
            scope: binding.scope,
            conversation: binding.conversation,
            operation: binding.operation,
            execution: binding.execution,
            generation: binding.execution_generation,
            command: binding.command_id,
            attempt: binding.attempt,
        };
        let Some(original) = binding.decode_command() else {
            return Err(InvalidFrame);
        };
        let pending = self.start_probe(
            release,
            target,
            link_matches,
            Some(&original),
            Some((binding.clone(), paid_deadline)),
        )?;
        Ok(PendingPersistedInputProbe { pending, binding })
    }

    fn start_probe(
        &self,
        release: ReleaseGates,
        target: ReadinessTarget,
        link_matches: impl FnOnce(&SessionEntry) -> bool,
        original: Option<&Command>,
        persisted: Option<(NativeInputGrantBinding, Instant)>,
    ) -> Result<PendingReadinessProbe, NativeCommandEnqueueError> {
        use NativeCommandEnqueueError::{Closed, Full, InvalidFrame, ReleaseDisabled, StaleScope};

        if !release.go_native_execution() {
            return Err(ReleaseDisabled);
        }
        let wire = GoNativeInputProbe {
            request_id: Uuid::now_v7().to_string(),
            command_id: target.command.to_string(),
            execution_id: target.execution.to_string(),
            execution_generation: target.generation,
            dispatch_attempt: target.attempt,
        };
        if target.conversation.is_nil()
            || target.operation.is_nil()
            || target.execution.is_nil()
            || target.command.is_nil()
            || !valid_probe(&wire)
        {
            return Err(InvalidFrame);
        }
        if let Some(command) = original {
            let Some(command::Kind::GoNativeInput(input)) = &command.kind else {
                return Err(InvalidFrame);
            };
            if !input.binding.as_ref().is_some_and(|b| {
                b.target_machine_id == target.scope.machine.to_string()
                    && b.restore_generation == target.scope.restore.to_string()
            }) || input
                .input
                .as_ref()
                .is_none_or(|i| i.conversation_id != target.conversation.to_string())
                || !valid_control_delivery(&GoNativeInputDelivery {
                    correlation: Some(wire.clone()),
                    offer_id: Uuid::now_v7().to_string(),
                    command: Some(command.clone()),
                })
            {
                return Err(InvalidFrame);
            }
        }
        if let Some((binding, _)) = &persisted
            && (!binding.valid()
                || target.scope != binding.scope
                || target.conversation != binding.conversation
                || target.operation != binding.operation
                || target.execution != binding.execution
                || target.generation != binding.execution_generation
                || target.command != binding.command_id
                || target.attempt != binding.attempt
                || original.is_none_or(|command| command.encode_to_vec() != binding.command_bytes))
        {
            return Err(InvalidFrame);
        }
        let original = original.map(Message::encode_to_vec);
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&target.scope.machine).ok_or(StaleScope)?;
        if entry.credential.is_empty() || !self.readiness_current(entry, target.scope) {
            return Err(StaleScope);
        }
        let data_key = entry
            .data
            .as_ref()
            .filter(|(_, cancel)| !cancel.is_cancelled())
            .ok_or(StaleScope)?
            .0;
        if !link_matches(entry) {
            return Err(StaleScope);
        }
        let now = Instant::now();
        entry.readiness.retain(|_, slot| slot.deadline > now);
        if entry.readiness.len() >= MAX_PROBES && !entry.readiness.contains_key(&target.execution) {
            return Err(Full);
        }
        let persisted = match persisted {
            Some((_, deadline)) if deadline <= now => return Err(StaleScope),
            Some((binding, _)) => Some(binding),
            None => None,
        };
        let deadline = now + PROBE_TIMEOUT;
        let (reply, receiver) = oneshot::channel();
        let previous = entry.readiness.insert(
            target.execution,
            ProbeSlot {
                #[cfg(feature = "testkit")]
                release,
                proof_ready: None,
                target,
                wire: wire.clone(),
                data_key,
                deadline,
                original,
                phase: Phase::Pending { reply, sent: false },
                persisted: persisted.clone(),
                queue_commit: None,
            },
        );
        if let Err(error) = entry.commands.try_send(ControlDown {
            msg: Some(control_down::Msg::GoNativeInputProbe(wire.clone())),
        }) {
            entry.readiness.remove(&target.execution);
            return Err(match error {
                mpsc::error::TrySendError::Full(_) => {
                    if let Some(previous) = previous {
                        entry.readiness.insert(target.execution, previous);
                    }
                    Full
                }
                mpsc::error::TrySendError::Closed(_) => Closed,
            });
        }
        Ok(PendingReadinessProbe {
            guard: ProbeGuard {
                registry: self.clone(),
                target,
                request: wire.request_id,
                credential: entry.credential.clone(),
                persisted,
            },
            reply: receiver,
            deadline,
        })
    }

    fn with_readiness_slot<R>(
        &self,
        lease: &ControlLease,
        credential: &[u8],
        wire: &GoNativeInputProbe,
        update: impl FnOnce(&mut SessionEntry, Uuid) -> R,
    ) -> Option<R> {
        let execution = Uuid::parse_str(&wire.execution_id).ok()?;
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&lease.machine_id).filter(|entry| {
            entry.key == lease.key
                && entry.info.connection_id == lease.connection_id
                && entry.credential == credential
        })?;
        let slot = entry.readiness.get(&execution)?;
        if &slot.wire != wire {
            return None;
        }
        let scope = slot.target.scope;
        if slot.deadline <= Instant::now()
            || !entry
                .data
                .as_ref()
                .is_some_and(|(key, _)| *key == slot.data_key)
            || !self.readiness_current(entry, scope)
        {
            entry.readiness.remove(&execution);
            return None;
        }
        Some(update(entry, execution))
    }

    pub(crate) fn mark_readiness_probe_sent(
        &self,
        lease: &ControlLease,
        credential: &[u8],
        wire: &GoNativeInputProbe,
    ) -> bool {
        self.with_readiness_slot(lease, credential, wire, |entry, execution| {
            let slot = entry
                .readiness
                .get_mut(&execution)
                .expect("current readiness slot");
            match &mut slot.phase {
                Phase::Pending { sent, .. } if !*sent => {
                    *sent = true;
                    true
                }
                _ => false,
            }
        })
        .unwrap_or(false)
    }

    /// Кадр уже занимает место в очереди, но до подтверждения транзакции
    /// Control не вправе начинать попытку. Потеря подтверждения закрывает выдачу.
    pub(crate) async fn await_enqueue_commit(
        &self,
        lease: &ControlLease,
        credential: &[u8],
        delivery: &GoNativeInputDelivery,
    ) -> bool {
        let Some(wire) = delivery.correlation.as_ref() else {
            return false;
        };
        let Some(Some(receipt)) = self.with_readiness_slot(lease, credential, wire, |entry, id| {
            let slot = entry.readiness.get_mut(&id)?;
            if !matches!(slot.phase, Phase::Queued(offer) if offer.to_string() == delivery.offer_id)
            {
                return None;
            }
            slot.queue_commit.take()
        }) else {
            return false;
        };
        receipt.await.is_ok()
    }

    // После снятия кадра с очереди версию и операцию берём только из живого
    // билета. База и сам конверт не могут восстановить это право.
    pub(crate) fn queued_grant(
        &self,
        scope: NativeCommandScope,
        delivery: &GoNativeInputDelivery,
    ) -> Option<(NativeInputGrantBinding, GrantProbe)> {
        let wire = delivery.correlation.as_ref()?;
        let mut entries = self.entries.lock().expect("session registry lock");
        let entry = entries.get_mut(&scope.machine)?;
        if !self.readiness_current(entry, scope) {
            return None;
        }
        let slot = entry
            .readiness
            .get(&wire.execution_id.parse::<Uuid>().ok()?)?;
        let Phase::Queued(issuance_id) = slot.phase else {
            return None;
        };
        let binding = slot.persisted.as_ref()?;
        let proof = slot.proof_ready.is_some();
        if slot.target.scope != scope
            || binding.scope != scope
            || slot.wire != *wire
            || delivery.offer_id != issuance_id.to_string()
            || delivery.command.as_ref()?.encode_to_vec() != binding.command_bytes
            || slot.deadline <= Instant::now()
            || (proof && !proof_supported(entry))
            || entry.data.as_ref()?.0 != slot.data_key
        {
            return None;
        }
        Some((
            binding.clone(),
            GrantProbe {
                issuance_id,
                request_id: wire.request_id.parse().ok()?,
                proof,
            },
        ))
    }

    #[cfg(any(test, feature = "testkit"))]
    pub(crate) fn attempt_delivery(
        &self,
        lease: &ControlLease,
        credential: &[u8],
        delivery: &GoNativeInputDelivery,
    ) -> bool {
        self.attempt_delivery_until(lease, credential, delivery, None)
    }

    pub(crate) fn attempt_delivery_until(
        &self,
        lease: &ControlLease,
        credential: &[u8],
        delivery: &GoNativeInputDelivery,
        paid: Option<Instant>,
    ) -> bool {
        if !valid_control_delivery(delivery) {
            return false;
        }
        let wire = delivery
            .correlation
            .as_ref()
            .expect("validated correlation");
        let bytes = delivery
            .command
            .as_ref()
            .expect("validated command")
            .encode_to_vec();
        self.with_readiness_slot(lease, credential, wire, |entry, execution| {
            let supported = proof_supported(entry);
            let slot = entry.readiness.get_mut(&execution).expect("current slot");
            let Phase::Queued(offer) = slot.phase else {
                return false;
            };
            if offer.to_string() != delivery.offer_id
                || slot.original.as_ref() != Some(&bytes)
                || slot.persisted.is_some() != paid.is_some()
                || (slot.proof_ready.is_some() && !supported)
                || slot.deadline <= Instant::now()
                || paid.is_some_and(|deadline| deadline <= Instant::now())
            {
                return false;
            }
            slot.original = None;
            slot.phase = Phase::Attempted(offer);
            true
        })
        .unwrap_or(false)
    }

    pub(crate) fn verify_attempted_delivery(
        &self,
        lease: &ControlLease,
        credential: &[u8],
        delivery: &GoNativeInputDelivery,
    ) -> bool {
        if !valid_control_delivery(delivery) || lease.is_revoked() || lease.cancel.is_cancelled() {
            return false;
        }
        let wire = delivery
            .correlation
            .as_ref()
            .expect("validated correlation");
        let Ok(offer) = Uuid::parse_str(&delivery.offer_id) else {
            return false;
        };
        let command = delivery.command.as_ref().expect("validated command");
        let command_bytes = command.encode_to_vec();
        let verified = self
            .with_readiness_slot(lease, credential, wire, |entry, execution| {
                let Some(slot) = entry.readiness.get(&execution) else {
                    return false;
                };
                let target = slot.target;
                let Some(persisted) = slot.persisted.as_ref() else {
                    return false;
                };
                target.scope.machine == lease.machine_id
                    && target.scope.connection == lease.connection_id
                    && target.command.to_string() == wire.command_id
                    && target.execution == execution
                    && target.generation == wire.execution_generation
                    && target.attempt == wire.dispatch_attempt
                    && command.command_id == target.command.to_string()
                    && command.execution_id == target.execution.to_string()
                    && command.execution_generation == target.generation
                    && command.dispatch_attempt == target.attempt
                    && persisted.command_bytes == command_bytes
                    && (slot.proof_ready.is_none() || proof_supported(entry))
                    && matches!(slot.phase, Phase::Attempted(id) if id == offer)
            })
            .unwrap_or(false);
        verified && !lease.is_revoked() && !lease.cancel.is_cancelled()
    }

    pub(crate) fn receive_readiness_reply(
        &self,
        lease: &ControlLease,
        credential: &[u8],
        reply: GoNativeInputReadinessReply,
    ) {
        if !valid_reply(&reply) {
            return;
        }
        let status = match Status::try_from(reply.status) {
            Ok(Status::ProbeReady) => {
                Ok(Uuid::parse_str(&reply.offer_id).expect("validated offer"))
            }
            Ok(Status::DeliveryBusy | Status::DeliveryStale) => {
                // Ответ снимает только подавление повтора этой попытки.
                // О передаче предыдущих попыток он ничего не говорит.
                let wire = reply.correlation.as_ref().expect("validated correlation");
                self.with_readiness_slot(lease, credential, wire, |entry, execution| {
                    let refused = match &entry.readiness[&execution].phase {
                        Phase::Attempted(id) => id.to_string() == reply.offer_id,
                        #[cfg(feature = "testkit")]
                        Phase::Observing(waiter) => waiter.offer() == reply.offer_id,
                        _ => false,
                    };
                    if refused {
                        entry.readiness.remove(&execution);
                    }
                });
                return;
            }
            Ok(Status::ProbeBusy) => Err(ProbeEnded::Busy),
            Ok(Status::ProbeStale) => Err(ProbeEnded::Stale),
            _ => return,
        };
        let wire = reply.correlation.as_ref().expect("validated correlation");
        let _ = self.with_readiness_slot(lease, credential, wire, |entry, execution| {
            if !matches!(
                entry.readiness[&execution].phase,
                Phase::Pending { sent: true, .. }
            ) {
                return;
            }
            let mut slot = entry
                .readiness
                .remove(&execution)
                .expect("current readiness slot");
            let proof = status.is_ok()
                && slot.persisted.is_some()
                && reply.go_native_input_reconcile_v1 == Some(true)
                && proof_supported(entry);
            slot.proof_ready = proof.then(|| reply.clone());
            let Phase::Pending { reply, .. } = slot.phase else {
                unreachable!("pending readiness slot");
            };
            let offer = status.as_ref().ok().copied();
            if reply.send(status.map(|id| (id, proof))).is_ok()
                && let Some(offer) = offer
            {
                slot.phase = Phase::Ready(offer);
                entry.readiness.insert(execution, slot);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    mod delivery_tests;
    use super::*;

    const CREDENTIAL: &[u8] = b"fixture";

    struct Fixture {
        registry: Registry,
        lease: ControlLease,
        _data: DataLease,
        commands: mpsc::Receiver<ControlDown>,
        target: ReadinessTarget,
    }

    impl Fixture {
        async fn new() -> Self {
            let registry = Registry::new(HubTimers {
                degraded_after: PROBE_TIMEOUT * 4,
                unavailable_after: PROBE_TIMEOUT * 8,
                ..HubTimers::default()
            });
            let owner = Uuid::now_v7();
            let restore = Uuid::now_v7();
            let machine = Uuid::now_v7();
            let connection = Uuid::now_v7();
            let (lease, commands) = registry
                .register(machine, connection, CREDENTIAL.to_vec())
                .unwrap();
            let capabilities = [
                CAPABILITY_GO_DECLARATIONS_V1,
                CAPABILITY_GO_NATIVE_CATALOG_V1,
                CAPABILITY_GO_NATIVE_EXECUTION_V1,
                CAPABILITY_GO_NATIVE_INPUT_READY_V1,
                go_native_execution::CAPABILITY_DATA_INCARNATION_V1,
            ]
            .map(str::to_owned);
            let accepted = registry.accept_control(&lease, &capabilities).unwrap();
            let hello = Hello {
                optional_capabilities: capabilities.to_vec(),
                data_incarnation: accepted.data_incarnation.map(|id| id.to_string()),
                ..Hello::default()
            };
            let control = registry
                .data_control(machine, connection, CREDENTIAL, &hello)
                .unwrap();
            let data = registry
                .attach_data_stream(
                    machine,
                    control.key,
                    0,
                    #[cfg(feature = "testkit")]
                    None,
                )
                .unwrap();
            let scope = registry
                .publish_test_readiness_scope(owner, machine, connection, restore)
                .await
                .unwrap();
            let target = ReadinessTarget {
                scope,
                conversation: Uuid::now_v7(),
                operation: Uuid::now_v7(),
                execution: Uuid::now_v7(),
                generation: 1,
                command: Uuid::now_v7(),
                attempt: 1,
            };
            Self {
                registry,
                lease,
                _data: data,
                commands,
                target,
            }
        }

        fn start(
            &self,
            target: ReadinessTarget,
        ) -> Result<PendingReadinessProbe, NativeCommandEnqueueError> {
            self.registry.start_test_readiness_probe(
                ReleaseGates::tests_with_go_native_execution(),
                target,
                CREDENTIAL,
            )
        }

        fn take_wire(&mut self) -> GoNativeInputProbe {
            let Some(control_down::Msg::GoNativeInputProbe(wire)) =
                self.commands.try_recv().unwrap().msg
            else {
                panic!("expected readiness probe");
            };
            wire
        }

        fn mark_sent(&self, wire: &GoNativeInputProbe) -> bool {
            self.registry
                .mark_readiness_probe_sent(&self.lease, CREDENTIAL, wire)
        }

        fn reply(&self, reply: GoNativeInputReadinessReply) {
            self.registry
                .receive_readiness_reply(&self.lease, CREDENTIAL, reply);
        }

        fn with_entry<R>(&self, f: impl FnOnce(&mut SessionEntry) -> R) -> R {
            let mut entries = self.registry.entries.lock().unwrap();
            f(entries.get_mut(&self.target.scope.machine).unwrap())
        }
    }

    #[tokio::test]
    async fn owner_input_data_requires_the_negotiated_original_pair() {
        let f = Fixture::new().await;
        let scope = f.target.scope;
        assert_eq!(f.registry.native_input_data(scope), Some(f._data.key));
        let ready = CAPABILITY_GO_NATIVE_INPUT_READY_V1.to_owned();
        f.with_entry(|entry| entry.capabilities.retain(|capability| capability != &ready));
        assert_eq!(f.registry.native_input_data(scope), None);
        f.with_entry(|entry| entry.capabilities.push(ready));
        let old_scope = NativeCommandScope {
            report_generation: scope.report_generation.saturating_sub(1),
            ..scope
        };
        assert_eq!(f.registry.native_input_data(old_scope), None);
        let replacement = f
            .registry
            .attach_data_to_control(scope.machine, scope.incarnation, 0)
            .unwrap();
        assert_ne!(replacement.key, f._data.key);
        assert_eq!(f.registry.native_input_data(scope), None);
    }

    fn result(wire: &GoNativeInputProbe, status: Status) -> GoNativeInputReadinessReply {
        GoNativeInputReadinessReply {
            go_native_input_reconcile_v1: None,
            correlation: Some(wire.clone()),
            status: status as i32,
            offer_id: match status {
                Status::ProbeReady | Status::DeliveryBusy | Status::DeliveryStale => {
                    Uuid::now_v7().to_string()
                }
                _ => String::new(),
            },
        }
    }

    #[tokio::test]
    async fn readiness_reply_requires_sent_exact_probe_and_ignores_delivery_phase() {
        let mut f = Fixture::new().await;
        let mut pending = f.start(f.target).unwrap();
        let wire = f.take_wire();
        f.reply(result(&wire, Status::ProbeReady));
        assert!(pending.reply.try_recv().is_err());
        assert!(f.mark_sent(&wire));
        assert!(!f.mark_sent(&wire));
        for wrong in [
            GoNativeInputProbe {
                request_id: Uuid::now_v7().to_string(),
                ..wire.clone()
            },
            GoNativeInputProbe {
                command_id: Uuid::now_v7().to_string(),
                ..wire.clone()
            },
            GoNativeInputProbe {
                execution_id: Uuid::now_v7().to_string(),
                ..wire.clone()
            },
            GoNativeInputProbe {
                execution_generation: 2,
                ..wire.clone()
            },
            GoNativeInputProbe {
                dispatch_attempt: 2,
                ..wire.clone()
            },
        ] {
            f.reply(result(&wrong, Status::ProbeReady));
        }
        f.reply(GoNativeInputReadinessReply {
            offer_id: wire.request_id.clone(),
            ..result(&wire, Status::ProbeReady)
        });
        f.reply(result(&wire, Status::DeliveryBusy));
        f.reply(result(&wire, Status::DeliveryStale));
        f.registry
            .receive_readiness_reply(&f.lease, b"wrong", result(&wire, Status::ProbeReady));
        assert!(pending.reply.try_recv().is_err());

        let ready = result(&wire, Status::ProbeReady);
        let offer = ready.offer_id.clone();
        f.reply(ready);
        f.reply(result(&wire, Status::ProbeReady));
        let ticket = pending.wait().await.unwrap();
        assert_eq!(ticket.offer.to_string(), offer);
        assert!(ticket.is_current());
        f.reply(result(&wire, Status::ProbeBusy));
        assert!(ticket.is_current());
    }

    #[tokio::test]
    async fn readiness_invalidation_before_wait_and_old_guard_drop_preserve_successor() {
        let mut f = Fixture::new().await;
        let a = f.start(f.target).unwrap();
        let wire_a = f.take_wire();
        assert!(f.mark_sent(&wire_a));
        f.reply(result(&wire_a, Status::ProbeReady));
        let b = f.start(f.target).unwrap();
        let wire_b = f.take_wire();
        assert!(f.mark_sent(&wire_b));
        assert!(matches!(a.wait().await, Err(ProbeEnded::Invalidated)));
        f.reply(result(&wire_a, Status::ProbeStale));
        f.reply(result(&wire_b, Status::ProbeBusy));
        assert!(matches!(b.wait().await, Err(ProbeEnded::Busy)));
        let c = f.start(f.target).unwrap();
        let wire_c = f.take_wire();
        assert!(f.mark_sent(&wire_c));
        f.reply(result(&wire_c, Status::ProbeStale));
        assert!(matches!(c.wait().await, Err(ProbeEnded::Stale)));
    }

    #[tokio::test]
    async fn readiness_slot_limit_and_channel_errors_leave_exact_capacity() {
        use NativeCommandEnqueueError::{Closed, Full};

        let mut f = Fixture::new().await;
        let mut pending = Vec::new();
        for _ in 0..MAX_PROBES {
            let target = ReadinessTarget {
                execution: Uuid::now_v7(),
                ..f.target
            };
            pending.push(f.start(target).unwrap());
            f.take_wire();
        }
        assert!(matches!(f.start(f.target), Err(Full)));
        drop(pending.pop());
        let next = f.start(f.target).unwrap();
        let wire = f.take_wire();
        drop(pending.pop());
        let filler = ReadinessTarget {
            execution: Uuid::now_v7(),
            ..f.target
        };
        let queue_capacity = f.with_entry(|entry| entry.commands.max_capacity());
        for _ in 0..queue_capacity {
            drop(f.start(filler).unwrap());
        }
        assert!(matches!(f.start(f.target), Err(Full)));
        assert!(f.mark_sent(&wire));
        f.reply(result(&wire, Status::ProbeStale));
        assert!(matches!(next.wait().await, Err(ProbeEnded::Stale)));
        f.commands.close();
        assert!(matches!(f.start(f.target), Err(Closed)));
        f.with_entry(|entry| assert!(!entry.readiness.contains_key(&f.target.execution)));
    }

    #[tokio::test]
    async fn readiness_publish_or_abort_and_data_changes_invalidate_exact_slot() {
        let mut f = Fixture::new().await;
        let machine = f.target.scope.machine;
        let link = f.lease.report_link();
        let a = f.start(f.target).unwrap();
        let wire_a = f.take_wire();
        assert!(f.mark_sent(&wire_a));
        f.reply(result(&wire_a, Status::ProbeReady));
        let ticket = a.wait().await.unwrap();
        let token = f.registry.begin_report_apply(machine, link).unwrap();
        assert!(matches!(
            f.start(f.target),
            Err(NativeCommandEnqueueError::StaleScope)
        ));
        f.registry.finish_report_apply(machine, link, token);
        assert!(!ticket.is_current());
        let b = f.start(f.target).unwrap();
        let wire_b = f.take_wire();
        assert!(f.mark_sent(&wire_b));
        drop(ticket);
        let scope = f.target.scope;
        f.target.scope = f
            .registry
            .publish_test_readiness_scope(scope.owner, machine, scope.connection, scope.restore)
            .await
            .unwrap();
        f.reply(result(&wire_b, Status::ProbeReady));
        assert!(matches!(b.wait().await, Err(ProbeEnded::Invalidated)));

        let c = f.start(f.target).unwrap();
        let wire_c = f.take_wire();
        assert!(f.mark_sent(&wire_c));
        let replacement = f
            .registry
            .attach_data(machine, scope.connection, CREDENTIAL)
            .unwrap();
        assert_eq!(f.registry.availability(machine), Availability::Available);
        f.reply(result(&wire_c, Status::ProbeReady));
        assert!(matches!(c.wait().await, Err(ProbeEnded::Invalidated)));
        let d = f.start(f.target).unwrap();
        let wire_d = f.take_wire();
        drop(replacement);
        assert!(!f.mark_sent(&wire_d));
        assert!(matches!(d.wait().await, Err(ProbeEnded::Invalidated)));
    }

    #[tokio::test]
    async fn readiness_revocation_and_same_hello_reconnect_discard_old_identity() {
        let mut f = Fixture::new().await;
        let scope = f.target.scope;
        let a = f.start(f.target).unwrap();
        let wire = f.take_wire();
        assert!(f.mark_sent(&wire));
        f.registry.revoke(scope.machine, scope.connection);
        let (replacement, mut commands) = f
            .registry
            .register(scope.machine, scope.connection, CREDENTIAL.to_vec())
            .unwrap();
        f.registry
            .accept_control(
                &replacement,
                &[
                    CAPABILITY_GO_DECLARATIONS_V1,
                    CAPABILITY_GO_NATIVE_CATALOG_V1,
                    CAPABILITY_GO_NATIVE_EXECUTION_V1,
                    CAPABILITY_GO_NATIVE_INPUT_READY_V1,
                ]
                .map(str::to_owned),
            )
            .unwrap();
        let _data = f
            .registry
            .attach_data(scope.machine, scope.connection, CREDENTIAL)
            .unwrap();
        f.target.scope = f
            .registry
            .publish_test_readiness_scope(
                scope.owner,
                scope.machine,
                scope.connection,
                scope.restore,
            )
            .await
            .unwrap();
        assert_ne!(scope.incarnation, f.target.scope.incarnation);
        let b = f.start(f.target).unwrap();
        let Some(control_down::Msg::GoNativeInputProbe(wire_b)) = commands.try_recv().unwrap().msg
        else {
            panic!("expected replacement probe");
        };
        assert!(!f.mark_sent(&wire_b));
        f.registry.receive_readiness_reply(
            &replacement,
            CREDENTIAL,
            result(&wire, Status::ProbeReady),
        );
        assert!(matches!(a.wait().await, Err(ProbeEnded::Invalidated)));
        assert!(
            f.registry
                .mark_readiness_probe_sent(&replacement, CREDENTIAL, &wire_b)
        );
        f.registry.receive_readiness_reply(
            &replacement,
            CREDENTIAL,
            result(&wire_b, Status::ProbeReady),
        );
        assert!(b.wait().await.unwrap().is_current());
    }

    #[tokio::test(start_paused = true)]
    async fn readiness_deadline_drop_and_gate_failures_leave_no_probe() {
        use NativeCommandEnqueueError::{ReleaseDisabled, StaleScope};

        let mut f = Fixture::new().await;
        let scope = f.target.scope;
        assert!(matches!(
            f.registry.start_test_readiness_probe(
                ReleaseGates::tests_without_go_native_execution(),
                f.target,
                CREDENTIAL
            ),
            Err(ReleaseDisabled)
        ));
        assert!(matches!(
            f.registry.start_test_readiness_probe(
                ReleaseGates::tests_with_go_native_execution(),
                f.target,
                b"wrong",
            ),
            Err(StaleScope)
        ));
        let stale = ReadinessTarget {
            scope: NativeCommandScope {
                report_generation: scope.report_generation + 1,
                ..scope
            },
            ..f.target
        };
        assert!(matches!(f.start(stale), Err(StaleScope)));
        for capability in [
            CAPABILITY_GO_NATIVE_EXECUTION_V1,
            CAPABILITY_GO_NATIVE_INPUT_READY_V1,
        ] {
            let mut removed = None;
            f.with_entry(|entry| {
                let idx = entry
                    .capabilities
                    .iter()
                    .position(|cap| cap == capability)
                    .unwrap();
                removed = Some(entry.capabilities.remove(idx));
            });
            assert!(matches!(f.start(f.target), Err(StaleScope)));
            f.with_entry(|entry| entry.capabilities.push(removed.unwrap()));
        }
        f.with_entry(|entry| entry.reconciled = false);
        assert!(matches!(f.start(f.target), Err(StaleScope)));
        assert!(f.registry.reconcile_control(&f.lease));
        assert!(matches!(
            f.commands.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        let a = f.start(f.target).unwrap();
        let wire_a = f.take_wire();
        tokio::time::advance(PROBE_TIMEOUT).await;
        assert!(matches!(a.wait().await, Err(ProbeEnded::Deadline)));
        assert!(!f.mark_sent(&wire_a));
        let b = f.start(f.target).unwrap();
        let wire_b = f.take_wire();
        drop(b);
        assert!(!f.mark_sent(&wire_b));
        f.with_entry(|entry| assert!(entry.readiness.is_empty()));
    }
}
