use canterlot_proto::worker::v1::{worker_control_server::WorkerControl, *};
use tonic::{Request, Response, Status, Streaming};
use uuid::Uuid;

use super::{
    HubGrpc, IngestLane, ReplyStream,
    auth::{self, AuthenticatedMachine},
};
use crate::go_native_approval::compact::{self as native_compact, DequeueDecision};
use crate::go_usage::legacy_drain::shutdown;

mod native_outcome;
#[cfg(test)]
mod polling_upgrade;

fn accepted_secret_v2(state: &HubGrpc, machine_id: Uuid, connection_id: Uuid) -> bool {
    state
        .registry
        .capabilities_for_connection(machine_id, connection_id)
        .is_some_and(|capabilities| {
            capabilities
                .iter()
                .any(|capability| capability == crate::session::CAPABILITY_SECRET_REQUESTS_V2)
        })
}

/// Последняя проверка очереди перед выдачей. У 1.80.x несогласованная
/// просьба обрывает Control. Команды проходят собственный допуск и учёт
/// outbox, а приватные кадры требуют ещё и проверки билета в цикле.
fn compatible_with_worker(frame: &control_down::Msg, caps: &[String]) -> bool {
    use crate::session::*;
    use canterlot_proto::limits::{
        CAPABILITY_GO_LEGACY_SHUTDOWN_V1, CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1,
    };
    use control_down::Msg as Down;

    let has = |name: &str| caps.iter().any(|cap| cap == name);
    match frame {
        Down::Command(_) => true,
        // Эти кадры выдаёт сам поток, вне очереди.
        Down::HelloReply(_) | Down::CjAck(_) | Down::HeartbeatAck(_) | Down::DiagnosticAck(_) => {
            false
        }
        Down::PollLimits(_) | Down::LimitsSnapshot(_) => has(CAPABILITY_PILOT_V1),
        Down::SuggestWorkdirs(_) => has(CAPABILITY_WORKDIR_SUGGEST_V1),
        Down::ReadOwner(_) => has(CAPABILITY_OWNER_INSTRUCTIONS_V1),
        Down::ListClaudeHistories(_) => has(CAPABILITY_CLAUDE_HISTORIES_V1),
        Down::ProbePath(_) => has(CAPABILITY_PATH_PROBE_V1),
        Down::SecretDeliver(_) => has(CAPABILITY_SECRET_REQUESTS_V2),
        Down::SchedulePrecheck(_) => has(CAPABILITY_SCHEDULE_PRECHECK_V1),
        Down::RunnersAssigned(_)
        | Down::RunnerToken(_)
        | Down::RunnerTokenRefused(_)
        | Down::OwnerJobAccepted(_)
        | Down::OwnerJobRefused(_) => has(CAPABILITY_RUNNERS_V1),
        Down::WriteOwner(_) | Down::ProjectInstructions(_) => has(CAPABILITY_INSTRUCTIONS_WRITE_V1),
        Down::RequestMcpServers(_) => has(CAPABILITY_MCP_SERVERS_V1),
        Down::McpConfig(_) => has(CAPABILITY_MCP_CONFIG_V1),
        Down::OpencodeCatalogSetting(_) | Down::RequestOpencodeCatalog(_) => {
            has(CAPABILITY_OPENCODE_CATALOG_V1)
        }
        Down::RequestOpencodeLogin(_) | Down::CancelOpencodeLogin(_) => {
            has(CAPABILITY_OPENCODE_LOGIN_V1)
        }
        Down::RequestSessionCatalog(request) => {
            session_catalog_capability(&request.harness).is_some_and(has)
        }
        Down::GoUsagePoll(_) => has(CAPABILITY_GO_USAGE_POLL_V1),
        Down::GoLegacySuppression(_) => has(CAPABILITY_GO_LEGACY_SUPPRESSION_V1),
        Down::GoLegacyDrain(request) => {
            has(CAPABILITY_GO_LEGACY_SUPPRESSION_V1)
                && has(CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1)
                && (!request.machine_shutdown || has(CAPABILITY_GO_LEGACY_SHUTDOWN_V1))
        }
        Down::GoNativeInputProbe(_) | Down::GoNativeInputDelivery(_) => {
            has(canterlot_proto::go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1)
        }
        Down::GoNativeInputReconcileRequest(_) => {
            #[cfg(feature = "testkit")]
            {
                has(canterlot_proto::go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1)
            }
            #[cfg(not(feature = "testkit"))]
            {
                false
            }
        }
        Down::JobQuietRequest(_) => has(crate::session::CAPABILITY_JOB_QUIET_V1),
    }
}

fn negotiated(state: &HubGrpc, machine_id: Uuid, connection_id: Uuid, wanted: &str) -> bool {
    state
        .registry
        .capabilities_for_connection(machine_id, connection_id)
        .is_some_and(|capabilities| capabilities.iter().any(|capability| capability == wanted))
}

/// Окончательное решение по приватному кадру сохранённого ввода: под замками
/// транзакции проверяем сохранённую власть и только затем переводим билет в
/// Attempted. Замки БД снимаются до отправки кадра в поток; ожидание ограничено,
/// чтобы Control продолжал обслуживать heartbeat и Stop. Точка линеаризации
/// решения о попытке — attempt_delivery под удерживаемыми замками БД; после
/// коммита и до выдачи кадра повторно сверяется живая идентичность попытки.
/// Разрыв связи с БД после этой границы закрывает выдачу, но не отзывает уже
/// отправленный кадр и не доказывает неотправку: исходная неопределённость и
/// плата сохраняются без автоматической повторной выдачи, возврата или
/// удалённого ограждения воркера.
async fn deliver_persisted_native_input(
    state: &HubGrpc,
    lease: &crate::session::ControlLease,
    owner_id: Uuid,
    connection_id: Uuid,
    credential: &[u8],
    delivery: &GoNativeInputDelivery,
) -> Option<tokio::time::Instant> {
    let pool = state.pool.clone();
    let registry = state.registry.clone();
    let limits = state.limits.clone();
    let lease_key = lease.key;
    let machine_id = lease.machine_id;
    let restore = state.installation.restore_generation;
    let future = async move {
        if !state.go_native_execution
            || !registry
                .await_enqueue_commit(lease, credential, delivery)
                .await
        {
            return None;
        }
        let control = crate::go_native_approval::ExecutionControl::capture(
            &registry,
            crate::go_native_approval::Scope {
                owner: owner_id,
                machine: machine_id,
                control: connection_id,
                restore,
            },
        )?;
        if control.incarnation() != lease_key {
            return None;
        }
        let mut tx = crate::db::begin(&pool).await.ok()?;
        if sqlx::query("set local lock_timeout = '300ms'")
            .execute(&mut *tx)
            .await
            .is_err()
        {
            let _ = tx.rollback().await;
            return None;
        }
        if sqlx::query("set local statement_timeout = '800ms'")
            .execute(&mut *tx)
            .await
            .is_err()
        {
            let _ = tx.rollback().await;
            return None;
        }
        let Ok(Some(deadline)) =
            crate::go_native_approval::lifecycle::grant::validate_native_input_dequeue_in_tx(
                &mut tx, &registry, control, delivery, &limits,
            )
            .await
        else {
            let _ = tx.rollback().await;
            return None;
        };
        if !registry.attempt_delivery_until(lease, credential, delivery, Some(deadline)) {
            let _ = tx.rollback().await;
            return None;
        }
        tx.commit().await.ok()?;
        Some(deadline)
    };
    tokio::time::timeout(std::time::Duration::from_millis(1200), future)
        .await
        .ok()
        .flatten()
}

/// Настройка каталога OpenCode, если она изменилась с прошлой отправки. Первая проверка
/// шлёт и отсутствие настройки: воркер мог помнить снятую, пока был не на связи.
async fn opencode_setting_if_changed(
    state: &HubGrpc,
    machine_id: Uuid,
    sent: &mut Option<Option<crate::opencode_catalog::OpenCodeSetting>>,
) -> Result<Option<ControlDown>, sqlx::Error> {
    let mut conn = state.pool.acquire().await?;
    let current = crate::opencode_catalog::load(&mut conn, machine_id).await?;
    if sent.as_ref() == Some(&current) {
        return Ok(None);
    }
    let filter = current.as_ref().map(|setting| setting.to_message());
    *sent = Some(current);
    Ok(Some(ControlDown {
        msg: Some(control_down::Msg::OpencodeCatalogSetting(
            OpenCodeCatalogSetting { filter },
        )),
    }))
}

#[derive(Default)]
struct LegacySuppressionSync {
    status: Option<bool>,
    shutdown: Option<shutdown::Target>,
    requested_epoch: Option<Uuid>,
    requested_retirement: Option<Uuid>,
    request: Option<GoLegacyDrain>,
}

/// Авторитетный статус одной локальной учётной записи `opencode`, объявленной
/// воркером для этого соединения. Владелец берётся из машины соединения, а не из
/// сообщения; ответ адресный и ограничен одной строкой lifecycle. Подавление
/// одностороннее до переподключения; разрешение `false` ждёт подтверждённую
/// область OpenCode на этом соединении и не спорит с объявлением.
async fn legacy_suppression_if_changed(
    state: &HubGrpc,
    owner_id: Uuid,
    lease: &crate::session::ControlLease,
    account: Option<&str>,
    sent: &mut LegacySuppressionSync,
) -> Result<Option<ControlDown>, sqlx::Error> {
    let machine_id = lease.machine_id;
    if !lease.is_current() {
        return Ok(None);
    }
    let Some(account) = account
        .filter(|account| account.is_empty() || canterlot_proto::limits::valid_account(account))
    else {
        return Ok(None);
    };
    let Some(channel) = state
        .registry
        .legacy_control_channel_for_connection(machine_id, lease.report_link())
    else {
        return Ok(None);
    };
    if channel.disputed || channel.report_sync_pending {
        return Ok(None);
    }
    let ack_enabled = channel
        .capabilities
        .iter()
        .any(|cap| cap == canterlot_proto::limits::CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1);
    let scope_confirmed = channel.announced_account.as_deref() == Some(account)
        && channel.report_scopes.as_ref().is_some_and(|scopes| {
            scopes
                .iter()
                .any(|(provider, known)| provider == "opencode" && known == account)
        });

    const NAMED: &str = "select activation_epoch from quota_pair_lifecycle
        where owner_id=$1 and provider='opencode' and account=$2 and mode='named'";
    #[cfg(feature = "fault-injection")]
    state
        .faults
        .pause(crate::fault_injection::Point::BeforeGoLegacyDrainSync)
        .await;
    let sync = async {
        if shutdown::closed(&mut *state.pool.acquire().await?, machine_id).await? {
            if owner_id != state.installation.owner_id {
                return Ok(None);
            }
            let mut tx = crate::db::begin(&state.pool).await?;
            sqlx::query("select id from machines where id=$1 for no key update")
                .bind(machine_id)
                .fetch_one(&mut *tx)
                .await?;
            crate::go_usage::legacy_drain::lock_owner_in_tx(&mut tx, owner_id).await?;
            let Some((request, target)) = shutdown::request(
                &mut tx,
                &state.registry,
                state.installation,
                lease,
                account,
                sent.shutdown,
            )
            .await?
            else {
                return Ok(None);
            };
            tx.commit().await?;
            sent.status = Some(true);
            sent.shutdown = Some(target);
            sent.request = Some(request.clone());
            return Ok(Some(control_down::Msg::GoLegacyDrain(request)));
        }
        if account.is_empty() || sent.shutdown.is_some() {
            return Ok(None);
        }
        let named: Option<Option<Uuid>> = sqlx::query_scalar(NAMED)
            .bind(owner_id)
            .bind(account)
            .fetch_optional(&state.pool)
            .await?;
        if sent.status == Some(true) {
            let Some(epoch) = named.flatten().filter(|_| ack_enabled) else {
                return Ok(None);
            };
            if Some(epoch) == sent.requested_epoch
                && crate::go_usage::legacy_drain::current_retirement(
                    &mut *state.pool.acquire().await?,
                    &state.registry,
                    owner_id,
                    machine_id,
                )
                .await?
                    == sent.requested_retirement
            {
                return Ok(None);
            }
        }
        if named.is_none() && (channel.suppressed || !scope_confirmed || sent.status == Some(false))
        {
            return Ok(None);
        }

        let mut tx = crate::db::begin(&state.pool).await?;
        sqlx::query("select id from machines where id=$1 for no key update")
            .bind(machine_id)
            .fetch_one(&mut *tx)
            .await?;
        if !lease.is_current() {
            return Ok(None);
        }
        crate::go_usage::legacy_drain::lock_owner_in_tx(&mut tx, owner_id).await?;
        crate::go_usage::lock_poll_pair_in_tx(&mut tx, owner_id, account).await?;
        if !lease.is_current() || shutdown::closed(&mut tx, machine_id).await? {
            return Ok(None);
        }
        let Some(channel) = state
            .registry
            .legacy_control_channel_for_connection(machine_id, lease.report_link())
        else {
            return Ok(None);
        };
        if channel.disputed
            || channel.report_sync_pending
            || channel.announced_account.as_deref() != Some(account)
        {
            return Ok(None);
        }
        let scope_confirmed = channel.report_scopes.as_ref().is_some_and(|scopes| {
            scopes
                .iter()
                .any(|(provider, known)| provider == "opencode" && known == account)
        });
        let named: Option<Option<Uuid>> = sqlx::query_scalar(NAMED)
            .bind(owner_id)
            .bind(account)
            .fetch_optional(&mut *tx)
            .await?;
        if let Some(epoch) = named {
            if let Some(epoch) = epoch.filter(|_| ack_enabled) {
                let retirement = crate::go_usage::legacy_drain::current_retirement(
                    &mut tx,
                    &state.registry,
                    owner_id,
                    machine_id,
                )
                .await?;
                if Some(epoch) != sent.requested_epoch || retirement != sent.requested_retirement {
                    let request = crate::go_usage::legacy_drain::request_in_tx(
                        &mut tx, owner_id, lease, account, epoch, retirement,
                    )
                    .await?;
                    tx.commit().await?;
                    sent.status = Some(true);
                    sent.requested_epoch = Some(epoch);
                    sent.requested_retirement = retirement;
                    sent.request = Some(request.clone());
                    return Ok(Some(control_down::Msg::GoLegacyDrain(request)));
                }
            }
            if sent.status == Some(true) {
                return Ok(None);
            }
            tx.commit().await?;
            sent.status = Some(true);
            return Ok(Some(control_down::Msg::GoLegacySuppression(
                GoLegacySuppression {
                    account: account.into(),
                    suppressed: true,
                },
            )));
        }
        if !scope_confirmed || channel.suppressed || sent.status.is_some() {
            return Ok(None);
        }
        crate::go_usage::legacy_drain::record_exposure_in_tx(
            &mut tx,
            owner_id,
            machine_id,
            account,
            !ack_enabled,
        )
        .await?;
        tx.commit().await?;
        sent.status = Some(false);
        Ok::<_, sqlx::Error>(Some(control_down::Msg::GoLegacySuppression(
            GoLegacySuppression {
                account: account.into(),
                suppressed: false,
            },
        )))
    };
    let msg = match tokio::time::timeout(std::time::Duration::from_millis(250), sync).await {
        Ok(result) => result?,
        Err(_) => {
            tracing::warn!(kind = "go_legacy_suppression_timeout", %machine_id,
                "legacy Go suppression database check timed out");
            return Ok(None);
        }
    };
    if matches!(
        msg,
        Some(control_down::Msg::GoLegacyDrain(_))
            | Some(control_down::Msg::GoLegacySuppression(
                GoLegacySuppression {
                    suppressed: true,
                    ..
                }
            ))
    ) {
        state.registry.mark_legacy_go_suppressed(lease).await;
    }
    Ok(msg
        .filter(|_| lease.is_current())
        .map(|msg| ControlDown { msg: Some(msg) }))
}

async fn acknowledge_shutdown(
    state: &HubGrpc,
    owner_id: Uuid,
    lease: &crate::session::ControlLease,
    request: &GoLegacyDrain,
    fence: &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = crate::db::begin(&state.pool).await?;
    sqlx::query("select id from machines where id=$1 for no key update")
        .bind(lease.machine_id)
        .fetch_one(&mut *tx)
        .await?;
    crate::go_usage::legacy_drain::lock_owner_in_tx(&mut tx, owner_id).await?;
    if owner_id != state.installation.owner_id
        || !shutdown::acknowledge(
            &mut tx,
            &state.registry,
            state.installation,
            lease,
            request,
            fence,
        )
        .await?
    {
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

async fn acknowledge_legacy_suppression(
    state: &HubGrpc,
    owner_id: Uuid,
    lease: &crate::session::ControlLease,
    request: &GoLegacyDrain,
) -> Result<bool, sqlx::Error> {
    let mut tx = crate::db::begin(&state.pool).await?;
    sqlx::query("select id from machines where id=$1 for no key update")
        .bind(lease.machine_id)
        .fetch_one(&mut *tx)
        .await?;
    crate::go_usage::legacy_drain::lock_owner_in_tx(&mut tx, owner_id).await?;
    crate::go_usage::lock_poll_pair_in_tx(&mut tx, owner_id, &request.account).await?;
    let stored = crate::go_usage::legacy_drain::acknowledge_in_tx(
        &mut tx,
        &state.registry,
        owner_id,
        lease,
        request,
    )
    .await?;
    tx.commit().await?;
    Ok(stored)
}

async fn legacy_resync_snapshot(
    state: &HubGrpc,
    machine_id: Uuid,
    connection_id: Uuid,
    account: Option<&str>,
    sent: Option<bool>,
) {
    if sent != Some(false) {
        return;
    }
    let Some(account) = account else {
        return;
    };
    match tokio::time::timeout(
        std::time::Duration::from_millis(250),
        crate::limits::push_confirmed_opencode_snapshot(
            &state.pool,
            &state.registry,
            machine_id,
            connection_id,
            account,
        ),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(
            kind = "legacy_snapshot_resync_failed",
            site = "legacy_snapshot", %connection_id, error = %crate::dberr::summary(&error),
            machine_id = %machine_id,
            "legacy OpenCode snapshot resync failed"
        ),
        Err(_) => tracing::warn!(
            kind = "legacy_snapshot_resync_timeout",
            machine_id = %machine_id,
            "legacy OpenCode snapshot resync timed out"
        ),
    }
}

async fn legacy_suppression_notice(
    notices: &mut Option<tokio::sync::broadcast::Receiver<std::sync::Arc<crate::bus::Notice>>>,
    scope: &str,
) -> Next {
    let Some(notices) = notices.as_mut() else {
        return std::future::pending().await;
    };
    let relevant = |notice: &crate::bus::Notice| {
        let invalidated = notice.scope == "*"
            || (notice.scope == scope && notice.kind == "limits_pair_invalidated");
        let matched =
            invalidated || (notice.scope == scope && notice.kind == "limits_providers_changed");
        (matched, invalidated)
    };
    loop {
        match notices.recv().await {
            Ok(notice) => {
                let (mut matched, mut invalidated) = relevant(&notice);
                loop {
                    match notices.try_recv() {
                        Ok(queued) => {
                            let (queued_matched, queued_invalidated) = relevant(&queued);
                            matched |= queued_matched;
                            invalidated |= queued_invalidated;
                        }
                        Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                        Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {
                            matched = true;
                            invalidated = true;
                            break;
                        }
                        Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
                    }
                }
                if matched {
                    return Next::GoSync { invalidated };
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                return Next::GoSync { invalidated: true };
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                return std::future::pending().await;
            }
        }
    }
}

fn negotiated_runners(state: &HubGrpc, machine_id: Uuid, connection_id: Uuid) -> bool {
    state
        .registry
        .capabilities_for_connection(machine_id, connection_id)
        .is_some_and(|capabilities| {
            capabilities
                .iter()
                .any(|capability| capability == crate::session::CAPABILITY_RUNNERS_V1)
        })
}

const MAX_DEFERRED_LEGACY: usize = 64;
const FAST_BUDGET: u32 = 4;
const FAST_ACK: u8 = 1;
const FAST_INBOUND: u8 = 2;
const FAST_NOTICE: u8 = 4;
const FAST_COMMAND: u8 = 8;
const FAST_DIAGNOSTIC: u8 = 16;

struct DeferredLegacy {
    command: ControlDown,
    meta: Option<crate::session::QuotaFrameMeta>,
}

fn go_snapshot_retry_condition(
    state: &HubGrpc,
    machine_id: Uuid,
    connection_id: Uuid,
    sent: Option<bool>,
    account: Option<&str>,
) -> bool {
    sent == Some(false)
        && account.is_some_and(|account| {
            state
                .registry
                .legacy_control_channel_for_connection(machine_id, connection_id)
                .is_some_and(|channel| crate::limits::legacy_go_snapshot_ready(&channel, account))
        })
}

fn take_quota_meta(
    state: &HubGrpc,
    machine_id: Uuid,
    connection_id: Uuid,
    command: &ControlDown,
) -> Option<crate::session::QuotaFrameMeta> {
    let frame = crate::limits_boundary::quota_frame_info(command)?;
    if frame.is_snapshot {
        state.registry.take_snapshot_meta(
            machine_id,
            connection_id,
            &frame.provider,
            &frame.account,
        )
    } else if frame.is_poll {
        state
            .registry
            .take_poll_meta(machine_id, connection_id, &frame.provider, &frame.account)
    } else {
        None
    }
}

fn command_meta_current(
    state: &HubGrpc,
    machine_id: Uuid,
    connection_id: Uuid,
    command: &ControlDown,
    meta: Option<crate::session::QuotaFrameMeta>,
) -> bool {
    let Some(meta) = meta else {
        return true;
    };
    let Some(frame) = crate::limits_boundary::quota_frame_info(command) else {
        return true;
    };
    state.registry.frame_meta_current(
        machine_id,
        connection_id,
        &frame.provider,
        &frame.account,
        frame.is_snapshot,
        meta,
    )
}

async fn settle_command(
    state: &HubGrpc,
    machine_id: Uuid,
    connection_id: Uuid,
    command: &ControlDown,
    meta: Option<crate::session::QuotaFrameMeta>,
    delivered: bool,
    allow_retry: bool,
) {
    let Some(meta) = meta else {
        return;
    };
    let Some(frame) = crate::limits_boundary::quota_frame_info(command) else {
        return;
    };
    if let Some(poll) = meta.controlled_poll {
        crate::go_usage::legacy_drain::settle_poll(&state.pool, poll, delivered).await;
    }
    if delivered {
        state.registry.settle_frame_delivered(
            machine_id,
            connection_id,
            &frame.provider,
            &frame.account,
            frame.is_snapshot,
            meta,
        );
    } else {
        if frame.is_poll
            && let Some(claimed_at) = meta.poll_claim
            && let Err(error) = crate::limits::release_poll_claim(
                &state.pool,
                &frame.provider,
                &frame.account,
                claimed_at,
            )
            .await
        {
            tracing::warn!(
                kind = "poll_claim_release_failed",
                site = "poll_release", %connection_id, error = %crate::dberr::summary(&error),
                machine_id = %machine_id,
                "dropped poll reservation release failed"
            );
        }
        state.registry.settle_frame_dropped(
            machine_id,
            connection_id,
            &frame.provider,
            &frame.account,
            frame.is_snapshot,
            meta,
            allow_retry,
        );
    }
}

// Команды растут с аддитивными полями; ожидание живёт на стеке один шаг.
#[allow(clippy::large_enum_variant)]
enum Next {
    Diagnostic(Option<DiagnosticAck>),
    Ack(Option<super::IngestReply>),
    Inbound(Result<Option<ControlUp>, Status>),
    Command(Option<(ControlDown, crate::session::CommandFrameKind)>),
    /// Пора сверить то, что хаб шлёт по изменению: раннеры несущей и настройку OpenCode.
    Periodic,
    /// Уведомление о смене подтверждённых именованных пар: обновить статус подавления.
    GoSync {
        invalidated: bool,
    },
    /// Ограниченный повтор несостоявшейся начальной выдачи OpenCode.
    GoRetry,
    /// Один шаг отложенной старой выдачи без монополии управляющего цикла.
    DrainDeferred,
    /// Конец раунда быстрых источников: вернуть им очередь без ожидания.
    ResetRound,
    #[cfg(feature = "fault-injection")]
    Fault(tonic::Code),
}

/// Ограниченные задачи приёма ответов одного управляющего соединения: поток не ждёт
/// базы, а одновременных записей не больше числа резервирований воркера.
struct GoUsageReplyTasks {
    slots: std::sync::Arc<tokio::sync::Semaphore>,
    cancel: tokio_util::sync::CancellationToken,
}

impl GoUsageReplyTasks {
    fn new(cancel: tokio_util::sync::CancellationToken) -> Self {
        Self {
            slots: std::sync::Arc::new(tokio::sync::Semaphore::new(
                crate::go_usage::MAX_GO_USAGE_POLL_RESERVATIONS,
            )),
            cancel,
        }
    }

    fn submit(
        &self,
        state: &HubGrpc,
        config: crate::go_usage::GoUsageSchedulerConfig,
        machine_id: Uuid,
        connection_id: Uuid,
        received_at: chrono::DateTime<chrono::Utc>,
        result: GoUsagePollResult,
    ) {
        let Ok(permit) = self.slots.clone().try_acquire_owned() else {
            tracing::warn!(
                kind = "go_usage_reply_backpressure",
                machine_id = %machine_id,
                connection_id = %connection_id,
                "go usage reply dropped because the bounded connection lane is full"
            );
            return;
        };
        let pool = state.pool.clone();
        let registry = state.registry.clone();
        let limits = state.limits.clone();
        let restore_generation = state.installation.restore_generation;
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let result = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                result = crate::go_usage::record_transport_reply(
                    &pool,
                    &registry,
                    &limits,
                    restore_generation,
                    &config,
                    machine_id,
                    connection_id,
                    received_at,
                    &result,
                ) => Some(result),
            };
            if let Some(Err(error)) = result {
                tracing::warn!(
                    kind = "go_usage_reply_database",
                    site = "go_usage_reply", error = %crate::dberr::summary(&error),
                    machine_id = %machine_id,
                    connection_id = %connection_id,
                    "go usage reply store failed"
                );
            }
            crate::go_usage::notify_poll_demand();
        });
    }
}

/// При окончании управляющего потока инвалидирует его незавершённые попытки опроса,
/// не задерживая закрытие потока ожиданием базы.
struct GoUsageDisconnectGuard {
    state: HubGrpc,
    config: crate::go_usage::GoUsageSchedulerConfig,
    machine_id: Uuid,
    connection_id: Uuid,
    handle: tokio::runtime::Handle,
    cancel: tokio_util::sync::CancellationToken,
}

impl Drop for GoUsageDisconnectGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
        let state = self.state.clone();
        let config = self.config.clone();
        let machine_id = self.machine_id;
        let connection_id = self.connection_id;
        self.handle.spawn(async move {
            let scheduler = crate::go_usage::GoUsageScheduler::new(
                state.pool.clone(),
                state.registry.clone(),
                state.limits.clone(),
                state.installation.restore_generation,
                config,
            );
            if let Err(error) = scheduler
                .disconnect_connection(machine_id, connection_id, chrono::Utc::now())
                .await
            {
                tracing::warn!(
                    kind = "go_usage_disconnect_database",
                    site = "go_usage_disconnect", error = %crate::dberr::summary(&error),
                    machine_id = %machine_id,
                    connection_id = %connection_id,
                    "go usage disconnect invalidation failed"
                );
            }
            crate::go_usage::notify_poll_demand();
        });
    }
}

#[tonic::async_trait]
impl WorkerControl for HubGrpc {
    type ControlStream = ReplyStream<ControlDown>;

    async fn control(
        &self,
        mut request: Request<Streaming<ControlUp>>,
    ) -> Result<Response<Self::ControlStream>, Status> {
        if let Err(mut error) = auth::intercept(&self.pool, &mut request).await {
            let correlation_id = super::diagnostics::correlate(&mut error);
            tracing::warn!(kind = "session_rejected", %correlation_id, site = "control_auth", reason = ?error.code(), machine_id = %uuid::Uuid::nil(), connection_id = %uuid::Uuid::nil(), stream = "control", "session authentication rejected");
            return Err(error);
        }
        let authenticated = request
            .extensions()
            .get::<AuthenticatedMachine>()
            .expect("authenticated machine")
            .clone();
        let machine_id = authenticated.machine_id;
        let mut inbound = request.into_inner();
        let state = self.clone();
        let output = async_stream::try_stream! {
            let mut session_log = super::revocation::SessionLog { machine_id, connection_id: uuid::Uuid::nil(), stream: "control",
                reason: "handshake_incomplete", cancelled: state.shutdown.clone(), accepted: false, diagnostic: None };
            let first = tokio::select! {
                biased;
                _ = state.shutdown.cancelled() => return,
                first = tokio::time::timeout(state.timers.handshake, inbound.message()) => first,
            }
                .map_err(|_| session_log.error("control_hello_timeout", Status::deadline_exceeded("stream handshake timed out")))?
                .map_err(|error| session_log.error("control_hello_receive", Status::new(error.code(), "stream receive failed")))?
                .ok_or_else(|| session_log.error("control_hello_missing", Status::invalid_argument("missing stream handshake")))?;
            let Some(control_up::Msg::Hello(hello)) = first.msg else {
                Err(session_log.error("control_hello_frame", Status::invalid_argument("first control message must be hello")))?;
                return;
            };
            #[cfg(feature = "fault-injection")]
            state.faults.hello(hello.clone());
            session_log.connection_id = uuid::Uuid::parse_str(&hello.connection_id).unwrap_or_default();
            let connection_id = match state.validate_hello(&hello, machine_id, StreamKind::Control) {
                Ok(id) => id,
                Err(rejected) => {
                    session_log.reason = super::rejection_kind(rejected.reason);
                    tracing::warn!(kind = "session_rejected", site = "control_hello_reject", reason = super::rejection_kind(rejected.reason),
                        machine_id = %machine_id, connection_id = ?uuid::Uuid::parse_str(&hello.connection_id).ok(), stream = "control", "handshake rejected");
                    let reply = HelloReply { result: Some(hello_reply::Result::Rejected(rejected)) };
                    yield session_log.checked(ControlDown { msg: Some(control_down::Msg::HelloReply(reply)) })?;
                    return;
                }
            };
            let caps = state.accepted_capabilities(&hello);
            let unsuppressible_legacy = state.go_usage_poll.is_some()
                && caps.iter().any(|cap| cap == crate::session::CAPABILITY_PILOT_V1)
                && !caps.iter().any(|cap| cap == crate::session::CAPABILITY_GO_LEGACY_SUPPRESSION_V1);
            let (owner_id, lease, commands) = match state.admit_control(machine_id, connection_id,
                Uuid::parse_str(&hello.cj_journal_id).expect("validated journal"), authenticated.credential.clone(), unsuppressible_legacy,
                caps.iter().any(|c| c==canterlot_proto::limits::CAPABILITY_GO_LEGACY_SHUTDOWN_V1)).await.map_err(|error| session_log.error("control_admission", error))? {
                Ok(session) => session,
                Err(rejected) => {
                    session_log.reason = super::rejection_kind(rejected.reason);
                    tracing::warn!(kind = "session_rejected", site = "control_hello_reject", reason = super::rejection_kind(rejected.reason), machine_id = %machine_id,
                        connection_id = %connection_id, stream = "control", "handshake rejected");
                    let reply = HelloReply { result: Some(hello_reply::Result::Rejected(rejected)) };
                    yield session_log.checked(ControlDown { msg: Some(control_down::Msg::HelloReply(reply)) })?;
                    return;
                }
            };
            let mut commands = state.registry.control_queue(&lease, commands);
            let reply = state.accepted(machine_id, &hello, caps).await;
            #[cfg(feature = "fault-injection")]
            state.faults.pause(crate::fault_injection::Point::BeforeControlAcceptedPublication).await;
            if !lease.is_current() {
                return;
            }
            let mut accepted = reply.map_err(|error| session_log.error("control_cursors", error))?;
            // Старый воркер копирует эту точку в Data и повторяет её при
            // переподключении. Её учитывает только управляющий поток.
            if !hello.truncated.is_empty() {
                #[cfg(feature = "fault-injection")]
                state.faults.pause(crate::fault_injection::Point::BeforeControlTruncationWrite).await;
                let mut tx = crate::db::begin(&state.pool).await
                    .map_err(|error| super::diagnostics::database("truncate_begin", Some(connection_id), &error, "database"))?;
                // Допуск замены берёт ту же строку до регистрации нового ключа.
                sqlx::query("select id from machines where id = $1 for no key update")
                    .bind(machine_id)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(|error| super::diagnostics::database("truncate_lock", Some(connection_id), &error, "database"))?;
                // Терминальная запись может взять счётчик событий до удаления стопа.
                // Дожидаемся ingest до записи стопов, в порядке ротации credentials.
                let active = sqlx::query("select machine_id from machine_credentials
                    where machine_id = $1 and token_sha256 = $2 and revoked_at is null for no key update")
                    .bind(machine_id)
                    .bind(&authenticated.credential)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(|error| super::diagnostics::database("truncate_credential", Some(connection_id), &error, "database"))?;
                if active.is_none() {
                    Err(session_log.error("truncate_revoked", Status::unauthenticated("credential_revoked")))?;
                }
                if !lease.is_current() {
                    return;
                }
                crate::ingest::note_truncated_journals(&mut tx, machine_id, &hello, &accepted.committed)
                    .await
                    .map_err(|error| session_log.error("truncate_record", Status::internal(error.to_string())))?;
                #[cfg(feature = "fault-injection")]
                state.faults.pause(crate::fault_injection::Point::BeforeControlTruncationCommit).await;
                if !lease.is_current() {
                    return;
                }
                tx.commit().await.map_err(|error| super::diagnostics::database("truncate_commit", Some(connection_id), &error, "database"))?;
                #[cfg(feature = "fault-injection")]
                state.faults.pause(crate::fault_injection::Point::AfterControlTruncationCommit).await;
            }
            if accepted.capabilities.iter().any(|c| c==canterlot_proto::diagnostics::CAPABILITY) {
                let source=crate::diagnostics::history::Source {
                    machine:machine_id,connection:connection_id,restore:state.installation.restore_generation,
                    journal:Uuid::parse_str(&hello.cj_journal_id).expect("validated journal"),
                    credential:authenticated.credential.clone(),live:Some((state.registry.clone(),lease.report_link())),
                };
                if matches!(tokio::time::timeout(std::time::Duration::from_secs(2), source.open(&state.pool)).await,Ok(Ok(()))) {
                    session_log.diagnostic=Some((state.pool.clone(),source));
                }else{
                    // Отказ только дополнительной возможности не лишает машину управления.
                    accepted.capabilities.retain(|c|c!=canterlot_proto::diagnostics::CAPABILITY);
                    tracing::warn!(kind="diagnostic_open_failed","diagnostic origin unavailable");
                }
            }
            let mut diagnostic_lane=super::diagnostics::Lane::default();
            let Some(acceptance) = state.registry.accept_control(&lease, &accepted.capabilities) else {
                return;
            };
            state.registry.set_quiet_session(&lease, &hello, &accepted.capabilities);
            #[cfg(feature = "testkit")]
            state.registry.remember_proof_control(&lease, &hello, &accepted);
            accepted.data_incarnation = acceptance.data_incarnation.map(|id| id.to_string());
            let peer_caps = accepted.capabilities.clone();
            let reply = HelloReply { result: Some(hello_reply::Result::Accepted(accepted)) };
            let go_usage_enabled = negotiated(
                &state,
                machine_id,
                connection_id,
                crate::session::CAPABILITY_GO_USAGE_POLL_V1,
            );
            let go_usage_config = state.go_usage_poll.clone();
            let go_usage_cancel = tokio_util::sync::CancellationToken::new();
            let reply_tasks = GoUsageReplyTasks::new(go_usage_cancel.clone());
            let _go_usage_disconnect = if go_usage_enabled {
                go_usage_config
                    .clone()
                    .map(|config| GoUsageDisconnectGuard {
                        state: state.clone(),
                        config,
                        machine_id,
                        connection_id,
                        handle: tokio::runtime::Handle::current(),
                        cancel: go_usage_cancel.clone(),
                    })
            } else {
                None
            };
            if go_usage_enabled {
                crate::go_usage::notify_poll_demand();
            }
            state.registry.set_secrets_epoch(machine_id, connection_id, hello.secrets_epoch.clone());
            if accepted_secret_v2(&state, machine_id, connection_id) && !hello.secrets_epoch.is_empty() {
                // Смена эпохи означает очищенный tmpfs: доставленные строки
                // становятся `lost`, а обязательства отзыва — созревшими.
                let pool = state.pool.clone();
                let registry = state.registry.clone();
                tokio::spawn(async move {
                    if let Err(error) = crate::secrets::on_hub_session_established(&pool, &registry, machine_id, connection_id).await {
                        tracing::error!(
                            kind = "secret_epoch_error",
                            site = "secret_epoch", %connection_id, error = %crate::dberr::summary(&error),
                            "secret epoch reconciliation failed"
                        );
                    }
                });
            }
            state.registry.observe_clock(machine_id,hello.machine_time_ms,chrono::Utc::now());
            let reply = session_log.checked(ControlDown { msg: Some(control_down::Msg::HelloReply(reply)) })?;
            #[cfg(feature = "fault-injection")]
            let mut failures = state.faults.failures();
            #[cfg(not(feature = "fault-injection"))]
            let mut failures = ();
            tracing::info!(kind = "session_accepted", reason = "handshake_accepted", machine_id = %machine_id,
                connection_id = %connection_id, stream = "control", "session accepted");
            session_log.accepted = true;
            session_log.reason = "stream_end";
            session_log.cancelled = lease.cancel.clone();
            let go_suppression_enabled = negotiated(
                &state,
                machine_id,
                connection_id,
                crate::session::CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
            );
            if !lease.is_current() {
                return;
            }
            yield reply;
            let cj_journal = Uuid::parse_str(&hello.cj_journal_id).ok();
            let mut lane = IngestLane::start_control(state.ingest.clone(), &lease, authenticated.credential.clone());
            // Раннеры несущей: список идёт, только если воркер согласовал `runners_v1`; первый
            // тик таймера приходит сразу, так что список уходит при подключении.
            let runners_enabled = negotiated_runners(&state, machine_id, connection_id);
            let mut runners_sent = super::runners::Sent::default();
            let opencode_enabled = negotiated(&state, machine_id, connection_id,
                crate::session::CAPABILITY_OPENCODE_CATALOG_V1);
            let mut opencode_sent = None;
            let mut go_suppression_account: Option<String> = None;
            let mut interrupted_account: Option<String> = None;
            let mut go_suppression_sent = LegacySuppressionSync::default();
            let mut go_suppression_disputed = false;
            let go_suppression_scope = format!("owner:{owner_id}:conversations");
            let mut go_suppression_notices = go_suppression_enabled
                .then(|| crate::bus::EventBus::local().subscribe());
            let periodic_enabled =
                runners_enabled || opencode_enabled || go_suppression_enabled;
            let mut next_periodic = tokio::time::Instant::now();
            let mut next_go_retry = tokio::time::Instant::now();
            let mut next_deferred = tokio::time::Instant::now();
            let mut served_fast: u8 = 0;
            let mut fast_turns: u32 = 0;
            let mut service_due = true;
            let mut service_turn: u8 = 0;
            let mut deferred_legacy: std::collections::VecDeque<DeferredLegacy> =
                std::collections::VecDeque::new();
            loop {
                let now = tokio::time::Instant::now();
                let go_retry_cond = go_suppression_enabled
                    && go_snapshot_retry_condition(
                        &state,
                        machine_id,
                        connection_id,
                        go_suppression_sent.status,
                        go_suppression_account.as_deref(),
                    );
                let mut service_kind: Option<u8> = None;
                if service_due {
                    let candidates = [
                        !deferred_legacy.is_empty(),
                        periodic_enabled && now >= next_periodic,
                        go_retry_cond && now >= next_go_retry,
                    ];
                    for offset in 0..3u8 {
                        let kind = (service_turn + offset) % 3;
                        if candidates[kind as usize] {
                            service_kind = Some(kind);
                            break;
                        }
                    }
                }
                let force_service = service_kind.is_some();
                let next = tokio::select! {
                    biased;
                    _ = state.shutdown.cancelled() => break,
                    _ = lease.cancel.cancelled() => break,
                    fault = fault_signal(&mut failures) => fault,
                    _ = std::future::ready(()), if service_kind == Some(0) => Next::DrainDeferred,
                    _ = std::future::ready(()), if service_kind == Some(1) => Next::Periodic,
                    _ = std::future::ready(()), if service_kind == Some(2) => Next::GoRetry,
                    ack = lane.next_ack(), if served_fast & FAST_ACK == 0 => Next::Ack(ack),
                    next = inbound.message(), if served_fast & FAST_INBOUND == 0 => Next::Inbound(next),
                    notice = legacy_suppression_notice(&mut go_suppression_notices, &go_suppression_scope), if served_fast & FAST_NOTICE == 0 => notice,
                    command = commands.recv(), if served_fast & FAST_COMMAND == 0 => Next::Command(command),
                    ack = diagnostic_lane.next(), if served_fast & FAST_DIAGNOSTIC == 0 => Next::Diagnostic(ack),
                    _ = tokio::time::sleep_until(next_deferred), if !force_service && !deferred_legacy.is_empty() => Next::DrainDeferred,
                    _ = tokio::time::sleep_until(next_periodic), if !force_service && periodic_enabled => Next::Periodic,
                    _ = tokio::time::sleep_until(next_go_retry), if !force_service && go_retry_cond => Next::GoRetry,
                    _ = tokio::task::yield_now(), if served_fast != 0 => Next::ResetRound,
                };
                match &next {
                    Next::Diagnostic(_) => {
                        served_fast |= FAST_DIAGNOSTIC;
                        fast_turns = fast_turns.saturating_add(1);
                    }
                    Next::Ack(_) => {
                        served_fast |= FAST_ACK;
                        fast_turns = fast_turns.saturating_add(1);
                    }
                    Next::Inbound(_) => {
                        served_fast |= FAST_INBOUND;
                        fast_turns = fast_turns.saturating_add(1);
                    }
                    Next::GoSync { .. } => {
                        served_fast |= FAST_NOTICE;
                        fast_turns = fast_turns.saturating_add(1);
                    }
                    Next::Command(_) => {
                        served_fast |= FAST_COMMAND;
                        fast_turns = fast_turns.saturating_add(1);
                    }
                    Next::ResetRound => served_fast = 0,
                    Next::DrainDeferred => {
                        service_due = false;
                        fast_turns = 0;
                        served_fast = 0;
                        service_turn = 1;
                    }
                    Next::Periodic => {
                        service_due = false;
                        fast_turns = 0;
                        served_fast = 0;
                        service_turn = 2;
                    }
                    Next::GoRetry => {
                        service_due = false;
                        fast_turns = 0;
                        served_fast = 0;
                        service_turn = 0;
                    }
                    #[cfg(feature = "fault-injection")]
                    Next::Fault(_) => {}
                }
                if fast_turns >= FAST_BUDGET {
                    fast_turns = 0;
                    service_due = true;
                }
                if !lease.is_current() {
                    break;
                }
                match next {
                    Next::ResetRound => {}
                    Next::Diagnostic(ack) => {
                        if let Some(ack)=ack {
                            yield session_log.checked(ControlDown { msg:Some(control_down::Msg::DiagnosticAck(ack)) })?;
                        }
                    }
                    Next::GoSync { invalidated } => {
                        if go_suppression_enabled {
                            if invalidated || go_suppression_sent.status != Some(false) {
                                match legacy_suppression_if_changed(
                                    &state,
                                    owner_id,
                                    &lease,
                                    go_suppression_account.as_deref(),
                                    &mut go_suppression_sent,
                                )
                                .await
                                {
                                    Ok(Some(status)) => {
                                        let allows = matches!(
                                            status.msg.as_ref(),
                                            Some(control_down::Msg::GoLegacySuppression(s))
                                                if !s.suppressed
                                        );
                                        yield session_log.checked(status)?;
                                        if allows {
                                            state.registry.mark_legacy_go_status_allowed(&lease);
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(error) => tracing::warn!(
                                        kind = "go_legacy_suppression_database",
                                        site = "legacy_status", %connection_id, error = %crate::dberr::summary(&error),
                                        machine_id = %machine_id,
                                        "legacy Go suppression status load failed"
                                    ),
                                }
                            }
                            legacy_resync_snapshot(
                                &state,
                                machine_id,
                                connection_id,
                                go_suppression_account.as_deref(),
                                go_suppression_sent.status,
                            )
                            .await;
                        }
                    }
                    Next::GoRetry => {
                        if go_suppression_enabled {
                            legacy_resync_snapshot(
                                &state,
                                machine_id,
                                connection_id,
                                go_suppression_account.as_deref(),
                                go_suppression_sent.status,
                            )
                            .await;
                        }
                        next_go_retry =
                            tokio::time::Instant::now() + std::time::Duration::from_millis(100);
                    }
                    Next::Periodic => {
                        if runners_enabled {
                            match state.runners_assigned_if_changed(machine_id, &mut runners_sent).await {
                                Ok(Some(list)) => { yield session_log.checked(list)?; }
                                Ok(None) => {}
                                Err(error) => tracing::warn!(kind = "runners_assigned_database",
                                    site = "runners_assigned", %connection_id, error = %crate::dberr::summary(&error), machine_id = %machine_id,
                                    "runner list check failed"),
                            }
                        }
                        if opencode_enabled {
                            match opencode_setting_if_changed(&state, machine_id, &mut opencode_sent).await {
                                Ok(Some(setting)) => { yield session_log.checked(setting)?; }
                                Ok(None) => {}
                                Err(error) => tracing::warn!(kind = "opencode_setting_database",
                                    site = "opencode_setting", %connection_id, error = %crate::dberr::summary(&error), machine_id = %machine_id,
                                    "OpenCode catalog setting check failed"),
                            }
                        }
                        if go_suppression_enabled {
                            match legacy_suppression_if_changed(
                                &state,
                                owner_id,
                                &lease,
                                go_suppression_account.as_deref(),
                                &mut go_suppression_sent,
                            )
                            .await
                            {
                                Ok(Some(status)) => {
                                    let allows = matches!(
                                        status.msg.as_ref(),
                                        Some(control_down::Msg::GoLegacySuppression(s))
                                            if !s.suppressed
                                    );
                                    yield session_log.checked(status)?;
                                    if allows {
                                        state.registry.mark_legacy_go_status_allowed(&lease);
                                    }
                                }
                                Ok(None) => {}
                                Err(error) => tracing::warn!(
                                    kind = "go_legacy_suppression_database",
                                    site = "legacy_resync", %connection_id, error = %crate::dberr::summary(&error),
                                    machine_id = %machine_id,
                                    "legacy Go suppression status load failed"
                                ),
                            }
                            legacy_resync_snapshot(
                                &state,
                                machine_id,
                                connection_id,
                                go_suppression_account.as_deref(),
                                go_suppression_sent.status,
                            )
                            .await;
                        }
                        next_periodic = tokio::time::Instant::now() + state.timers.dispatch_sweep;
                    }
                    Next::Ack(ack) => {
                        let Some(ack) = ack else { break; };
                        let ack = match ack {
                            Ok(ack) => ack,
                            Err((site, error)) => {
                                let error = state
                                    .revoked_by_ingest(machine_id, connection_id, lease.key, error)
                                    .await;
                                Err(session_log.error(site, error))?
                            }
                        };
                        let Some(ack) = ack else {
                            if !state.registry.reconcile_control(&lease) {
                                break;
                            }
                            continue;
                        };
                        #[cfg(feature = "fault-injection")]
                        if state.faults.ack(&state.pool, machine_id, &ack).await { continue; }
                        if !lease.is_current() {
                            break;
                        }
                        yield session_log.checked(ControlDown { msg: Some(control_down::Msg::CjAck(ack)) })?;
                    }
                    Next::Inbound(next) => {
                        let Some(message) = next.map_err(|error| session_log.error("control_receive", Status::new(error.code(), "stream receive failed")))? else { break; };
                        match message.msg {
                            Some(control_up::Msg::GoNativeInputReconcileReply(_reply)) => {
                                #[cfg(feature = "testkit")]
                                state.registry.receive_observation(&lease, &authenticated.credential, _reply);
                            }
                            Some(control_up::Msg::GoNativeInputReadinessReply(reply)) => {
                                if state.go_native_execution {
                                    state.registry.receive_readiness_reply(&lease, &authenticated.credential, reply);
                                }
                            }
                            Some(control_up::Msg::Heartbeat(Heartbeat { seq, machine_time_ms, .. })) => {
                                state.registry.observe_clock(machine_id,machine_time_ms,chrono::Utc::now());
                                if !state.registry.heartbeat(machine_id, lease.key) { break; }
                                yield session_log.checked(ControlDown { msg: Some(control_down::Msg::HeartbeatAck(HeartbeatAck { seq })) })?;
                            }
                            Some(control_up::Msg::MachineReport(report)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_PILOT_V1){Err(session_log.error("control_cap_machine_report", Status::invalid_argument("capability_missing")))?;}
                                lane.submit_report(report).map_err(|error|session_log.error("control_machine_report_queue", error))?;
                            }
                            Some(control_up::Msg::DiagnosticBatch(batch)) => {
                                if let Some((pool,source))=&session_log.diagnostic {
                                    diagnostic_lane.offer(pool,source,batch);
                                }else{
                                    Err(session_log.error("control_cap_diagnostic", Status::invalid_argument("capability_missing")))?;
                                }
                            }
                            Some(control_up::Msg::JobQuietReply(reply)) => {
                                if !negotiated(
                                    &state,
                                    machine_id,
                                    connection_id,
                                    crate::session::CAPABILITY_JOB_QUIET_V1,
                                ) {
                                    Err(session_log.error(
                                        "control_cap_job_quiet_reply",
                                        Status::invalid_argument("capability_missing"),
                                    ))?;
                                }
                                if !canterlot_proto::job_quiet::valid_reply(&reply) {
                                    Err(session_log.error(
                                        "control_job_quiet_malformed",
                                        Status::invalid_argument("malformed_quiet_reply"),
                                    ))?;
                                }
                                state.registry.receive_quiet_reply(&lease, &reply);
                            }
                            Some(control_up::Msg::MachineMetrics(metrics)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_PILOT_V1){Err(session_log.error("control_cap_machine_metrics", Status::invalid_argument("capability_missing")))?;}
                                // Отложенная выборка не калибрует часы; смещение фиксируем до очереди.
                                let sample = crate::machine_info::SampleTime::capture(Some((&state.registry, lease.report_link())), machine_id, metrics.machine_time_ms);
                                lane.submit_metrics(metrics, sample);
                            }
                            Some(control_up::Msg::LimitsReport(report)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_PILOT_V1){Err(session_log.error("control_cap_limits_report", Status::invalid_argument("capability_missing")))?;}
                                let intake = crate::ingest::capture_limits_intake(
                                    Some(&state.registry),
                                    machine_id,
                                    Some(connection_id),
                                    report,
                                    true,
                                );
                                lane.submit_limits(intake);
                            }
                            Some(control_up::Msg::LeaseState(lease_state)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_RESOURCE_LEASE_V1){Err(session_log.error("control_cap_lease_state", Status::invalid_argument("capability_missing")))?;}
                                lane.submit_lease(lease_state);
                            }
                            Some(control_up::Msg::JobsReport(report)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_JOBS_INPLACE_V1){Err(session_log.error("control_cap_jobs_report", Status::invalid_argument("capability_missing")))?;}
                                lane.submit_jobs_report(report).map_err(|error| session_log.error("control_jobs_report_queue", error))?;
                            }
                            Some(control_up::Msg::JobLogChunk(chunk)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_JOBS_INPLACE_V1){Err(session_log.error("control_cap_job_log_chunk", Status::invalid_argument("capability_missing")))?;}
                                lane.submit_job_chunk(chunk);
                            }
                            Some(control_up::Msg::WorkdirSuggestions(reply)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_WORKDIR_SUGGEST_V1){Err(session_log.error("control_cap_workdir_suggestions", Status::invalid_argument("capability_missing")))?;}
                                state.registry.finish_suggest(machine_id, reply);
                            }
                            Some(control_up::Msg::ClaudeHistories(reply)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_CLAUDE_HISTORIES_V1){Err(session_log.error("control_cap_claude_histories", Status::invalid_argument("capability_missing")))?;}
                                state.registry.finish_histories(machine_id, reply);
                            }
                            Some(control_up::Msg::MachineWatch(watch)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_WATCHDOG_V1){Err(session_log.error("control_cap_machine_watch", Status::invalid_argument("capability_missing")))?;}
                                lane.submit_watch(watch);
                            }
                            Some(control_up::Msg::PathProbe(reply)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_PATH_PROBE_V1){Err(session_log.error("control_cap_path_probe", Status::invalid_argument("capability_missing")))?;}
                                state.registry.finish_probe(machine_id, reply);
                            }
                            Some(control_up::Msg::PrecheckResult(reply)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_SCHEDULE_PRECHECK_V1){Err(session_log.error("control_cap_precheck_result", Status::invalid_argument("capability_missing")))?;}
                                state.registry.finish_precheck(machine_id, connection_id, reply);
                            }
                            Some(control_up::Msg::SessionCatalog(reply)) => {
                                let harness = reply.request.as_ref().map(|request| request.harness.as_str()).unwrap_or("");
                                if !state.registry.has_session_catalog_capability(machine_id, harness){Err(session_log.error("control_cap_session_catalog", Status::invalid_argument("capability_missing")))?;}
                                state.registry.finish_session_catalog(machine_id, connection_id, reply);
                            }
                            Some(control_up::Msg::OwnerOverview(reply)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_OWNER_INSTRUCTIONS_V1){Err(session_log.error("control_cap_owner_overview", Status::invalid_argument("capability_missing")))?;}
                                state.registry.finish_owner_overview(machine_id, reply);
                            }
                            Some(control_up::Msg::OwnerFile(reply)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_OWNER_INSTRUCTIONS_V1){Err(session_log.error("control_cap_owner_file", Status::invalid_argument("capability_missing")))?;}
                                state.registry.finish_owner_file(machine_id, reply);
                            }
                            Some(control_up::Msg::OwnerWrite(reply)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_INSTRUCTIONS_WRITE_V1){Err(session_log.error("control_cap_owner_write", Status::invalid_argument("capability_missing")))?;}
                                state.registry.finish_owner_write(machine_id, reply);
                            }
                            Some(control_up::Msg::ProjectInstructions(reply)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_INSTRUCTIONS_WRITE_V1){Err(session_log.error("control_cap_project_instructions", Status::invalid_argument("capability_missing")))?;}
                                state.registry.finish_project_instructions(machine_id, reply);
                            }
                            Some(control_up::Msg::McpServers(reply)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_MCP_SERVERS_V1){Err(session_log.error("control_cap_mcp_servers", Status::invalid_argument("capability_missing")))?;}
                                state.registry.finish_mcp_servers(machine_id, reply);
                            }
                            Some(control_up::Msg::OpencodeCatalog(reply)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_OPENCODE_CATALOG_V1){Err(session_log.error("control_cap_opencode_catalog", Status::invalid_argument("capability_missing")))?;}
                                state.registry.finish_opencode_catalog(machine_id, reply);
                            }
                            Some(control_up::Msg::OpencodeLogin(reply)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_OPENCODE_LOGIN_V1){Err(session_log.error("control_cap_opencode_login", Status::invalid_argument("capability_missing")))?;}
                                if let Err(error) = crate::opencode_login::apply_state(&state.pool, machine_id, &reply, chrono::Utc::now()).await {
                                    tracing::warn!(kind = "opencode_login_database", site = "opencode_login", %connection_id, error = %crate::dberr::summary(&error), machine_id = %machine_id, "login state store failed");
                                }
                            }
                            Some(control_up::Msg::McpConfigResult(reply)) => {
                                if !state.registry.has_capability(machine_id,crate::session::CAPABILITY_MCP_CONFIG_V1){Err(session_log.error("control_cap_mcp_config_result", Status::invalid_argument("capability_missing")))?;}
                                state.registry.finish_mcp_config(machine_id, reply);
                            }
                            Some(control_up::Msg::CjRecords(records)) => {
                                if Uuid::parse_str(&records.journal_id).ok() != cj_journal {
                                    Err(session_log.error("control_cj_record", Status::invalid_argument("invalid_record")))?;
                                }
                                lane.submit(records).map_err(|error| session_log.error("control_cj_queue", error))?;
                            }
                            Some(control_up::Msg::RunnerTokenRequest(request)) => {
                                if !runners_enabled { Err(session_log.error("control_cap_runner_token_request", Status::invalid_argument("capability_missing")))?; }
                                let reply = state.runner_token_reply(machine_id, &request).await.map_err(|error| session_log.error("control_runner_token", error))?;
                                yield session_log.checked(reply)?;
                            }
                            Some(control_up::Msg::RunnerObservation(observation)) => {
                                if !runners_enabled { Err(session_log.error("control_cap_runner_observation", Status::invalid_argument("capability_missing")))?; }
                                state.runner_observation(machine_id, &observation).await.map_err(|error| session_log.error("control_runner_observation", error))?;
                            }
                            Some(control_up::Msg::OwnerJobSubmit(submit)) => {
                                if !runners_enabled { Err(session_log.error("control_cap_owner_job_submit", Status::invalid_argument("capability_missing")))?; }
                                let reply = state.owner_job_reply(machine_id, &submit).await.map_err(|error| session_log.error("control_owner_job", error))?;
                                yield session_log.checked(reply)?;
                            }
                            Some(control_up::Msg::ReconcileReport(report)) => {
                                lane.submit_reconcile(report).map_err(|error| session_log.error("control_reconcile_queue", error))?;
                            }
                            Some(control_up::Msg::GoUsagePollResult(result)) => {
                                if !negotiated(
                                    &state,
                                    machine_id,
                                    connection_id,
                                    crate::session::CAPABILITY_GO_USAGE_POLL_V1,
                                ) {
                                    Err(session_log.error("control_cap_go_usage_poll_result", Status::invalid_argument("capability_missing")))?;
                                }
                                let received_at = chrono::Utc::now();
                                if !state.registry.go_usage_poll_current(
                                    machine_id,
                                    connection_id,
                                    crate::session::CAPABILITY_GO_USAGE_POLL_V1,
                                ) {
                                    tracing::warn!(
                                        kind = "go_usage_reply_stale_connection",
                                        machine_id = %machine_id,
                                        connection_id = %connection_id,
                                        "go usage reply ignored on a replaced control connection"
                                    );
                                } else if let Some(config) = go_usage_config.clone() {
                                    reply_tasks.submit(
                                        &state,
                                        config,
                                        machine_id,
                                        connection_id,
                                        received_at,
                                        result,
                                    );
                                }
                            }
                            Some(control_up::Msg::NamedGoCommandOutcome(outcome)) => {
                                if !negotiated(
                                    &state,
                                    machine_id,
                                    connection_id,
                                    crate::session::CAPABILITY_GO_EXECUTION_V1,
                                ) {
                                    Err(session_log.error("control_cap_named_go_command_outcome", Status::invalid_argument("capability_missing")))?;
                                }
                                if !state.registry.go_usage_poll_current(
                                    machine_id,
                                    connection_id,
                                    crate::session::CAPABILITY_GO_EXECUTION_V1,
                                ) {
                                    tracing::debug!(
                                        kind = "named_go_outcome_stale_connection",
                                        machine_id = %machine_id,
                                        connection_id = %connection_id,
                                        "named go outcome ignored on a replaced control connection"
                                    );
                                } else if !canterlot_proto::limits::valid_named_go_command_outcome(&outcome) {
                                    tracing::debug!(
                                        kind = "named_go_outcome_malformed",
                                        machine_id = %machine_id,
                                        connection_id = %connection_id,
                                        "malformed named go outcome ignored"
                                    );
                                } else {
                                    match crate::go_named::apply_named_command_outcome(
                                        &state.pool,
                                        machine_id,
                                        connection_id,
                                        state.installation.restore_generation,
                                        &outcome,
                                        || {
                                            state.registry.go_usage_poll_current(
                                                machine_id,
                                                connection_id,
                                                crate::session::CAPABILITY_GO_EXECUTION_V1,
                                            )
                                        },
                                    )
                                    .await
                                    {
                                        Ok(crate::go_named::NamedOutcomeApply::Conflict) => {
                                            tracing::warn!(
                                                kind = "named_go_command_conflict",
                                                machine_id = %machine_id,
                                                command_id = %outcome.command_id,
                                                dispatch_attempt = outcome.dispatch_attempt,
                                                "named command conflict reported by worker"
                                            );
                                        }
                                        Ok(crate::go_named::NamedOutcomeApply::Ignored) => {}
                                        Err(error) => {
                                            tracing::warn!(
                                                kind = "named_go_outcome_database",
                                                site = "named_go_outcome", %connection_id, error = %crate::dberr::summary(&error),
                                                machine_id = %machine_id,
                                                "named go outcome store failed"
                                            );
                                        }
                                    }
                                }
                            }
                            Some(control_up::Msg::NativeGoCommandOutcome(outcome)) => {
                                if Box::pin(native_outcome::matches(
                                    &state, &lease, owner_id, &authenticated.credential, &outcome,
                                )).await {
                                    continue;
                                }
                                Err(session_log.error("control_cap_native_go_command_outcome", Status::invalid_argument("capability_missing")))?;
                            }
                            Some(control_up::Msg::GoLegacySuppressionAck(ack)) => {
                                if !negotiated(&state, machine_id, connection_id,
                                    canterlot_proto::limits::CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1)
                                {
                                    Err(session_log.error("control_cap_go_legacy_suppression_ack", Status::invalid_argument("capability_missing")))?;
                                }
                                if let Some(request) = ack.request
                                    && !go_suppression_disputed
                                    && go_suppression_sent.request.as_ref() == Some(&request)
                                    && request.connection_id == hello.connection_id
                                    && canterlot_proto::limits::valid_go_legacy_drain(&request)
                                {
                                    let apply = Box::pin(async {
                                        if request.machine_shutdown {
                                            acknowledge_shutdown(&state,owner_id,&lease,&request,&ack.worker_fence).await
                                        } else {
                                            acknowledge_legacy_suppression(&state,owner_id,&lease,&request).await
                                        }
                                    });
                                    match tokio::time::timeout(std::time::Duration::from_millis(250), apply).await {
                                        Ok(Ok(true)) => {
                                            go_suppression_sent.request = None;
                                            crate::go_usage::notify_poll_demand();
                                        }
                                        _ => {
                                            // Повтор возможен только для ещё живого потока.
                                            go_suppression_sent.shutdown = None;
                                            go_suppression_sent.requested_epoch = None;
                                            go_suppression_sent.request = None;
                                        }
                                    }
                                }
                            }
                            Some(control_up::Msg::GoLegacyAccount(announcement)) => {
                                if !go_suppression_enabled {
                                    Err(session_log.error("control_cap_go_legacy_account", Status::invalid_argument("capability_missing")))?;
                                }
                                let supports_shutdown = negotiated(&state, machine_id, connection_id,
                                    canterlot_proto::limits::CAPABILITY_GO_LEGACY_SHUTDOWN_V1);
                                let interrupted = (!announcement.interrupted_account.is_empty())
                                    .then_some(announcement.interrupted_account);
                                if (canterlot_proto::limits::valid_account(&announcement.account)
                                    || (announcement.account.is_empty() && supports_shutdown))
                                    && interrupted.as_deref().is_none_or(|a| supports_shutdown && canterlot_proto::limits::valid_account(a)) {
                                    if go_suppression_disputed {
                                        // После спора новые объявления не открывают старый путь.
                                    } else {
                                        let first = go_suppression_account.is_none();
                                        if let Some(first) = &go_suppression_account
                                            && (*first != announcement.account || interrupted != interrupted_account)
                                        {
                                            go_suppression_disputed = true;
                                            state.registry.dispute_legacy_go_account(&lease).await;
                                            tracing::warn!(
                                                kind = "go_legacy_account_disputed",
                                                machine_id = %machine_id,
                                                "conflicting legacy Go account announcement closes the disputed scope"
                                            );
                                        } else if first {
                                            go_suppression_account = Some(announcement.account.clone());
                                            if let Some(account) = interrupted.as_deref() {
                                                tokio::time::timeout(std::time::Duration::from_millis(250),
                                                    shutdown::record_interruption(&state.pool,owner_id,&lease,account))
                                                    .await.ok().and_then(Result::ok)
                                                    .ok_or_else(|| session_log.error("control_legacy_interruption", Status::unavailable("legacy_interruption_unavailable")))?;
                                            }
                                            interrupted_account = interrupted;
                                            state.registry.announce_legacy_go(&lease, &announcement.account, interrupted_account.as_deref()).await;
                                        }
                                        if !go_suppression_disputed
                                            && go_suppression_account.as_deref()
                                                == Some(announcement.account.as_str())
                                        {
                                            match legacy_suppression_if_changed(
                                                &state,
                                                owner_id,
                                                &lease,
                                                go_suppression_account.as_deref(),
                                                &mut go_suppression_sent,
                                            )
                                            .await
                                            {
                                                Ok(Some(status)) => {
                                                    let allows = matches!(
                                                        status.msg.as_ref(),
                                                        Some(control_down::Msg::GoLegacySuppression(s))
                                                            if !s.suppressed
                                                    );
                                                    yield session_log.checked(status)?;
                                                    if allows {
                                                        state.registry.mark_legacy_go_status_allowed(&lease);
                                                    }
                                                }
                                                Ok(None) => {}
                                                Err(error) => tracing::warn!(
                                                    kind = "go_legacy_suppression_database",
                                                    site = "legacy_interruption_status", %connection_id, error = %crate::dberr::summary(&error),
                                                    machine_id = %machine_id,
                                                    "legacy Go suppression status load failed"
                                                ),
                                            }
                                            legacy_resync_snapshot(
                                                &state,
                                                machine_id,
                                                connection_id,
                                                go_suppression_account.as_deref(),
                                                go_suppression_sent.status,
                                            )
                                            .await;
                                        }
                                    }
                                } else {
                                    if supports_shutdown {
                                        go_suppression_disputed = true;
                                        state.registry.dispute_legacy_go_account(&lease).await;
                                    }
                                    tracing::warn!(
                                        kind = "go_legacy_account_invalid",
                                        machine_id = %machine_id,
                                        "invalid legacy Go account announcement ignored"
                                    );
                                }
                            }
                            _ => Err(session_log.error("control_unexpected_frame", Status::invalid_argument("unexpected control message")))?,
                        }
                    }
                    Next::Command(command) => {
                        let Some((command, _kind)) = command else { break; };
                        let Some(frame) = &command.msg else { session_log.reason = "command_stored_timeout"; break; };
                        if !compatible_with_worker(frame, &peer_caps) {
                            let meta = take_quota_meta(&state, machine_id, connection_id, &command);
                            settle_command(&state, machine_id, connection_id, &command, meta, false, false).await;
                            tracing::debug!(site = "control_peer_capability", %connection_id,
                                "unnegotiated control frame suppressed");
                            continue;
                        }
                        #[cfg(feature = "fault-injection")]
                        {
                            tokio::select! {
                                biased;
                                _ = state.shutdown.cancelled() => break,
                                _ = lease.cancel.cancelled() => break,
                                _ = state.faults.pause(crate::fault_injection::Point::BeforeCommandSend) => {},
                            }
                        }
                        if let Some(control_down::Msg::Command(_start)) = &command.msg
                            && matches!(&_start.kind, Some(command::Kind::GoNativeStart(_)))
                        {
                            if let crate::session::CommandFrameKind::NativeStart(handoff) = _kind {
                                #[cfg(feature = "fault-injection")]
                                tokio::select! {
                                    biased;
                                    _ = state.shutdown.cancelled() => break,
                                    _ = lease.cancel.cancelled() => break,
                                    _ = state.faults.pause(crate::fault_injection::Point::BeforeNativeStartSend) => {},
                                }
                                let scope = handoff.scope();
                                if state.go_native_execution
                                    && scope.owner == owner_id && scope.machine == machine_id
                                    && scope.connection == connection_id && scope.incarnation == lease.key
                                    && scope.restore == state.installation.restore_generation
                                    && crate::go_native_approval::start::authorize_dequeue(
                                        &state.pool, &state.registry, *handoff, _start, &state.limits,
                                    ).await
                                    && !state.shutdown.is_cancelled() && lease.is_current()
                                {
                                    #[cfg(feature = "fault-injection")]
                                    state.faults.command(_start.clone(), connection_id);
                                    yield session_log.checked(command)?;
                                }
                            }
                            continue;
                        }
                        if let Some(control_down::Msg::Command(compact)) = &command.msg
                            && matches!(&compact.kind, Some(command::Kind::GoNativeCompact(_)))
                        {
                            if let crate::session::CommandFrameKind::NativeCompact(handoff) = _kind {
                                let scope = handoff.scope();
                                if !state.go_native_execution || scope.owner != owner_id
                                    || scope.machine != machine_id || scope.connection != connection_id
                                    || scope.incarnation != lease.key
                                    || scope.restore != state.installation.restore_generation
                                {
                                    continue;
                                }
                                let decision = native_compact::authorize_dequeue(
                                    &state.pool, &state.registry, &handoff, compact, &state.limits,
                                ).await;
                                let current = !state.shutdown.is_cancelled() && lease.is_current();
                                if current && decision == DequeueDecision::Authorized {
                                    #[cfg(feature = "fault-injection")]
                                    state.faults.command(compact.clone(), connection_id);
                                    yield session_log.checked(command)?;
                                } else {
                                    let refused = current && decision == DequeueDecision::Refused;
                                    if refused || cfg!(feature = "fault-injection") {
                                        let pool = state.pool.clone();
                                        let compact = compact.clone();
                                        #[cfg(feature = "fault-injection")]
                                        let faults = state.faults.clone();
                                        tokio::spawn(async move {
                                            if refused {
                                                native_compact::settle_refusal(&pool, *handoff, &compact).await;
                                            }
                                            #[cfg(feature = "fault-injection")]
                                            faults.pause(crate::fault_injection::Point::AfterNativeCompactRefusal).await;
                                        });
                                    }
                                }
                            }
                            continue;
                        }
                        // Только единственный читатель приватной очереди может выдать
                        // сверку. Предыдущее решение о доставке к этому моменту завершено.
                        if let Some(control_down::Msg::GoNativeInputReconcileRequest(_request)) = &command.msg {
                            #[cfg(feature = "testkit")]
                            if _kind == crate::session::CommandFrameKind::GrantObservation
                                && state.registry.send_observation(
                                    &state.pool, &state.limits, &lease, &authenticated.credential, _request
                                ).await
                                && !state.shutdown.is_cancelled() && lease.is_current()
                            {
                                yield session_log.checked(command)?;
                            }
                            continue;
                        }
                        if let Some(control_down::Msg::GoNativeInputDelivery(delivery)) = &command.msg {
                            let delivered = match _kind {
                                crate::session::CommandFrameKind::PersistedGrant => {
                                    let deadline = Box::pin(deliver_persisted_native_input(
                                        &state,
                                        &lease,
                                        owner_id,
                                        connection_id,
                                        &authenticated.credential,
                                        delivery,
                                    )).await;
                                    if let Some(deadline) = deadline.filter(|_| !state.shutdown.is_cancelled()) {
                                        #[cfg(feature = "fault-injection")]
                                        let allowed = tokio::select! {
                                            biased;
                                            _ = state.shutdown.cancelled() => false,
                                            _ = lease.cancel.cancelled() => false,
                                            _ = state.faults.pause(
                                                crate::fault_injection::Point::BeforePrivateDeliveryYield
                                            ) => true,
                                        };
                                        #[cfg(not(feature = "fault-injection"))]
                                        let allowed = true;
                                        allowed
                                            && !state.shutdown.is_cancelled()
                                            && deadline > tokio::time::Instant::now()
                                            && state.registry.verify_attempted_delivery(
                                                &lease,
                                                &authenticated.credential,
                                                delivery,
                                            )
                                    } else {
                                        false
                                    }
                                }
                                #[cfg(any(test, feature = "testkit"))]
                                crate::session::CommandFrameKind::TestTransport => {
                                    match tokio::time::timeout(
                                        std::time::Duration::from_millis(300),
                                        crate::go_native_approval::lifecycle::grant::delivery_command_is_persisted(
                                            &state.pool,
                                            delivery,
                                        ),
                                    )
                                    .await
                                    {
                                        Ok(Ok(false)) => state.registry.attempt_delivery(
                                            &lease,
                                            &authenticated.credential,
                                            delivery,
                                        ),
                                        _ => false,
                                    }
                                }
                                #[cfg(feature = "testkit")]
                                crate::session::CommandFrameKind::GrantObservation => false,
                                crate::session::CommandFrameKind::NativeStart(_)
                                | crate::session::CommandFrameKind::NativeCompact(_)
                                | crate::session::CommandFrameKind::Ordinary => false,
                            };
                            if delivered {
                                yield session_log.checked(command)?;
                            }
                            continue;
                        }
                        if let Some(control_down::Msg::GoNativeInputProbe(probe)) = &command.msg {
                            if state.go_native_execution
                                && state.registry.mark_readiness_probe_sent(&lease, &authenticated.credential, probe)
                            {
                                yield session_log.checked(command)?;
                            }
                            continue;
                        }
                        let meta = take_quota_meta(&state, machine_id, connection_id, &command);
                        if !command_meta_current(&state, machine_id, connection_id, &command, meta) {
                            settle_command(&state, machine_id, connection_id, &command, meta, false, false).await;
                            tracing::debug!(
                                kind = "legacy_limits_message_dropped",
                                reason = "stale_generation",
                                machine_id = %machine_id,
                                connection_id = %connection_id,
                                "queued legacy limits snapshot superseded by another report generation"
                            );
                        } else {
                            match crate::limits::legacy_queued_delivery_state(
                                &state.pool,
                                &state.registry,
                                machine_id,
                                connection_id,
                                &command,
                            )
                            .await
                            {
                                crate::limits::LegacyQueuedState::Deliver => {
                                    if command_meta_current(
                                        &state,
                                        machine_id,
                                        connection_id,
                                        &command,
                                        meta,
                                    ) {
                                        #[cfg(feature = "fault-injection")]
                                        if let Some(control_down::Msg::Command(value)) = &command.msg {
                                            state.faults.command(value.clone(), connection_id);
                                        }
                                        let delivered = meta.is_some().then(|| command.clone());
                                        yield session_log.checked(command)?;
                                        if let Some(delivered) = delivered {
                                            settle_command(&state, machine_id, connection_id, &delivered, meta, true, false).await;
                                        }
                                    } else {
                                        settle_command(&state, machine_id, connection_id, &command, meta, false, false).await;
                                        tracing::debug!(
                                            kind = "legacy_limits_message_dropped",
                                            reason = "stale_generation",
                                            machine_id = %machine_id,
                                            connection_id = %connection_id,
                                            "queued legacy limits snapshot superseded before handoff"
                                        );
                                    }
                                }
                                crate::limits::LegacyQueuedState::Pending => {
                                    if deferred_legacy.len() < MAX_DEFERRED_LEGACY {
                                        deferred_legacy.push_back(DeferredLegacy { command, meta });
                                    } else {
                                        settle_command(&state, machine_id, connection_id, &command, meta, false, true).await;
                                        tracing::debug!(
                                            kind = "legacy_limits_message_dropped",
                                            reason = "pending_backlog",
                                            machine_id = %machine_id,
                                            connection_id = %connection_id,
                                            "queued legacy limits message dropped while report sync backlog is full"
                                        );
                                    }
                                }
                                crate::limits::LegacyQueuedState::Drop => {
                                    settle_command(&state, machine_id, connection_id, &command, meta, false, true).await;
                                    tracing::debug!(
                                        kind = "legacy_limits_message_dropped",
                                        reason = "address",
                                        machine_id = %machine_id,
                                        connection_id = %connection_id,
                                        "queued legacy limits message is no longer addressable"
                                    );
                                }
                            }
                        }
                    }
                    Next::DrainDeferred => {
                        if let Some(DeferredLegacy { command, meta }) = deferred_legacy.pop_front() {
                            #[cfg(feature = "fault-injection")]
                            {
                                tokio::select! {
                                    biased;
                                    _ = state.shutdown.cancelled() => break,
                                    _ = lease.cancel.cancelled() => break,
                                    _ = state.faults.pause(crate::fault_injection::Point::BeforeCommandSend) => {}
                                }
                            }
                            if !command_meta_current(&state, machine_id, connection_id, &command, meta) {
                                settle_command(&state, machine_id, connection_id, &command, meta, false, false).await;
                                tracing::debug!(
                                    kind = "legacy_limits_message_dropped",
                                    reason = "stale_generation",
                                    machine_id = %machine_id,
                                    connection_id = %connection_id,
                                    "deferred legacy limits snapshot superseded by another report generation"
                                );
                            } else {
                                match crate::limits::legacy_queued_delivery_state(
                                    &state.pool,
                                    &state.registry,
                                    machine_id,
                                    connection_id,
                                    &command,
                                )
                                .await
                                {
                                    crate::limits::LegacyQueuedState::Deliver => {
                                        if command_meta_current(
                                            &state,
                                            machine_id,
                                            connection_id,
                                            &command,
                                            meta,
                                        ) {
                                            #[cfg(feature = "fault-injection")]
                                            if let Some(control_down::Msg::Command(value)) = &command.msg {
                                                state.faults.command(value.clone(), connection_id);
                                            }
                                            let delivered = meta.is_some().then(|| command.clone());
                                            yield session_log.checked(command)?;
                                            if let Some(delivered) = delivered {
                                                settle_command(&state, machine_id, connection_id, &delivered, meta, true, false).await;
                                            }
                                        } else {
                                            settle_command(&state, machine_id, connection_id, &command, meta, false, false).await;
                                        }
                                    }
                                    crate::limits::LegacyQueuedState::Pending => {
                                        deferred_legacy.push_back(DeferredLegacy { command, meta });
                                    }
                                    crate::limits::LegacyQueuedState::Drop => {
                                        settle_command(&state, machine_id, connection_id, &command, meta, false, true).await;
                                        tracing::debug!(
                                            kind = "legacy_limits_message_dropped",
                                            reason = "address",
                                            machine_id = %machine_id,
                                            connection_id = %connection_id,
                                            "queued legacy limits message is no longer addressable"
                                        );
                                    }
                                }
                            }
                        }
                        next_deferred =
                            tokio::time::Instant::now() + std::time::Duration::from_millis(10);
                    }
                    #[cfg(feature = "fault-injection")]
                    Next::Fault(code) => Err(session_log.error("control_fault", Status::new(code, "injected transport failure")))?,
                }
            }
            if lease.is_revoked() {
                session_log.reason = "credential_revoked";
                Err(session_log.error("control_revoked", Status::unauthenticated("credential_revoked")))?;
            }
        };
        Ok(Response::new(Box::pin(output)))
    }
}

#[cfg(feature = "fault-injection")]
async fn fault_signal(failures: &mut tokio::sync::broadcast::Receiver<tonic::Code>) -> Next {
    loop {
        match failures.recv().await {
            Ok(code) => return Next::Fault(code),
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                return std::future::pending().await;
            }
        }
    }
}

#[cfg(not(feature = "fault-injection"))]
fn fault_signal(_: &mut ()) -> std::future::Pending<Next> {
    std::future::pending()
}
