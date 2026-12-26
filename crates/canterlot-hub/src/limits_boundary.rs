//! Единая граница старых сообщений лимитов: только этот модуль собирает и
//! ставит в очередь `LimitsSnapshot` и `PollLimits` после проверки адресата.

use std::collections::BTreeSet;
use std::time::Duration;

use canterlot_proto::{
    limits::MAX_MESSAGE_BYTES,
    worker::v1::{ControlDown, LimitObservation, LimitsSnapshot, PollLimits, control_down},
};
use chrono::{DateTime, TimeDelta, Utc};
use prost::Message;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    limits::{self, ProviderLimits, Window, legacy_go_awaiting_status, legacy_go_snapshot_ready},
    session::{LegacyControlChannel, LimitsSnapshotDecision, Registry},
};

/// Описание старого кадра лимитов для финальной проверки перед выдачей.
pub(crate) struct QuotaFrameInfo {
    pub provider: String,
    pub account: String,
    pub snapshot_ok: bool,
    pub is_snapshot: bool,
    pub is_poll: bool,
}

pub(crate) fn quota_frame_info(command: &ControlDown) -> Option<QuotaFrameInfo> {
    match command.msg.as_ref() {
        Some(control_down::Msg::LimitsSnapshot(snapshot)) => Some(QuotaFrameInfo {
            provider: snapshot.provider.clone(),
            account: snapshot.account.clone(),
            snapshot_ok: snapshot
                .current
                .iter()
                .all(|o| o.provider == snapshot.provider && o.account == snapshot.account),
            is_snapshot: true,
            is_poll: false,
        }),
        Some(control_down::Msg::PollLimits(poll)) => Some(QuotaFrameInfo {
            provider: poll.provider.clone(),
            account: poll.account.clone(),
            snapshot_ok: true,
            is_snapshot: false,
            is_poll: true,
        }),
        _ => None,
    }
}

pub(crate) fn snapshot_provider_account(message: &ControlDown) -> Option<(&str, &str)> {
    match message.msg.as_ref() {
        Some(control_down::Msg::LimitsSnapshot(snapshot)) => {
            Some((snapshot.provider.as_str(), snapshot.account.as_str()))
        }
        _ => None,
    }
}

// Время наблюдения уходит в часах машины-получателя: часы хаба минус смещение сеанса.
fn snapshot_message(
    provider: &str,
    account: &str,
    stored: Option<&ProviderLimits>,
    offset: Option<chrono::Duration>,
) -> ControlDown {
    let mut observations = Vec::new();
    if let Some(p) = stored {
        for (window, state) in [
            (Window::FiveHour, &p.five_hour),
            (Window::Weekly, &p.weekly),
            (Window::Monthly, &p.monthly),
            (Window::WeeklyFable, &p.weekly_fable),
        ] {
            if let Some(s) = state {
                let seen = s.observed_at - offset.unwrap_or_default();
                observations.push(LimitObservation {
                    provider: provider.into(),
                    window: window.proto(),
                    used_permille: u32::from(s.used_permille),
                    resets_at_ms: s
                        .resets_at
                        .map_or(0, |at| at.timestamp_millis().max(0) as u64),
                    observed_machine_ms: seen.timestamp_millis().max(0) as u64,
                    data_confidence: p.data_confidence.proto(),
                    account: account.into(),
                });
            }
        }
    }
    ControlDown {
        msg: Some(control_down::Msg::LimitsSnapshot(LimitsSnapshot {
            provider: provider.into(),
            current: observations,
            weekly_reserve_active: stored.is_some_and(|p| p.weekly_reserve_active),
            account: account.into(),
        })),
    }
}

/// Начальная синхронизация OpenCode после подтверждения объявления или
/// восстановления после таймаута: шлёт текущий снимок пары на то же соединение,
/// если старый путь разрешён и снимок ещё не был поставлен.
pub(crate) async fn push_confirmed_opencode_snapshot(
    pool: &PgPool,
    registry: &Registry,
    machine_id: Uuid,
    connection_id: Uuid,
    account: &str,
) -> Result<(), sqlx::Error> {
    let Some(channel) = registry.legacy_control_channel_for_connection(machine_id, connection_id)
    else {
        return Ok(());
    };
    if !legacy_go_snapshot_ready(&channel, account) {
        return Ok(());
    }
    let generation = channel.report_generation;
    let Some(meta) =
        registry.reserve_snapshot_order(machine_id, connection_id, generation, "opencode", account)
    else {
        return Ok(());
    };
    let stored = limits::stored_provider(pool, "opencode", account).await?;
    let Some(fresh) = registry.legacy_control_channel_for_connection(machine_id, connection_id)
    else {
        return Ok(());
    };
    if fresh.report_generation != generation || !legacy_go_snapshot_ready(&fresh, account) {
        return Ok(());
    }
    let message = snapshot_message(
        "opencode",
        account,
        stored.as_ref(),
        registry.clock_offset(machine_id),
    );
    if message.encoded_len() > MAX_MESSAGE_BYTES {
        return Ok(());
    }
    match registry.try_enqueue_snapshot_ordered(
        machine_id,
        connection_id,
        meta,
        "opencode",
        account,
        message,
    ) {
        crate::session::SnapshotEnqueue::Sent => {}
        crate::session::SnapshotEnqueue::Full => {
            registry.note_snapshot_retry(
                machine_id,
                connection_id,
                generation,
                "opencode",
                account,
            );
        }
        crate::session::SnapshotEnqueue::Stale => {}
    }
    Ok(())
}

/// Снимок состояния пары уходит только подтверждённым прежним адресатам. Полный
/// канал не отзывает живое соединение: заменяемый снимок можно потерять, не
/// выдавая недоставленное за отправленное. Перед самой отправкой адрес и
/// доступность перепроверяются после ожидания чтения пары.
pub(crate) async fn push_limits_snapshot(
    pool: &PgPool,
    registry: &Registry,
    provider: &str,
    account: &str,
) -> Result<usize, sqlx::Error> {
    let recipients = {
        let mut conn = pool.acquire().await?;
        let machines = limits::offering_machines(&mut conn, provider, account).await?;
        let mut recipients = Vec::new();
        for machine in machines {
            #[cfg(feature = "testkit")]
            registry
                .testkit_pause_at_limits_snapshot_decision(machine, provider, account)
                .await;
            let channel = match registry.decide_limits_snapshot(machine, provider, account) {
                LimitsSnapshotDecision::Publish(channel) => channel,
                LimitsSnapshotDecision::Deferred | LimitsSnapshotDecision::Skip => continue,
            };
            if limits::legacy_limits_address_allowed(
                &mut conn, machine, provider, account, &channel,
            )
            .await?
            {
                recipients.push((machine, channel.connection_id, channel.report_generation));
            }
        }
        recipients
    };
    let mut reserved = Vec::new();
    for (machine, connection_id, generation) in recipients {
        if let Some(meta) =
            registry.reserve_snapshot_order(machine, connection_id, generation, provider, account)
        {
            reserved.push((machine, connection_id, generation, meta));
        }
    }
    let stored = limits::stored_provider(pool, provider, account).await?;
    #[cfg(feature = "testkit")]
    registry
        .testkit_pause_limits_snapshot_publication(provider, account)
        .await;
    let mut sent = 0;
    let mut conn = pool.acquire().await?;
    for (machine, connection_id, generation, meta) in reserved {
        let Some(channel) = registry.legacy_control_channel_for_connection(machine, connection_id)
        else {
            continue;
        };
        if channel.report_generation != generation
            || legacy_go_awaiting_status(&channel, provider)
            || !limits::legacy_limits_address_allowed(
                &mut conn, machine, provider, account, &channel,
            )
            .await?
        {
            continue;
        }
        let Some(fresh) = registry.legacy_control_channel_for_connection(machine, connection_id)
        else {
            continue;
        };
        if fresh.report_generation != generation || legacy_go_awaiting_status(&fresh, provider) {
            continue;
        }
        let message = snapshot_message(
            provider,
            account,
            stored.as_ref(),
            registry.clock_offset(machine),
        );
        if message.encoded_len() > MAX_MESSAGE_BYTES {
            return Err(sqlx::Error::InvalidArgument("limits snapshot bound".into()));
        }
        match registry.try_enqueue_snapshot_ordered(
            machine,
            connection_id,
            meta,
            provider,
            account,
            message,
        ) {
            crate::session::SnapshotEnqueue::Sent => sent += 1,
            crate::session::SnapshotEnqueue::Full => {
                registry.note_snapshot_retry(machine, connection_id, generation, provider, account);
                tracing::debug!(
                    kind = "limits_snapshot_dropped",
                    provider,
                    machine_id = %machine,
                    "control queue full; replaceable limits snapshot dropped"
                );
            }
            crate::session::SnapshotEnqueue::Stale => {}
        }
    }
    Ok(sent)
}

pub(crate) async fn push_machine_snapshot(
    pool: &PgPool,
    registry: &Registry,
    machine: Uuid,
) -> Result<(), sqlx::Error> {
    let Some(channel) = registry.legacy_control_channel(machine) else {
        return Ok(());
    };
    let Some(scopes) = channel.report_scopes.clone() else {
        return Ok(());
    };
    let connection_id = channel.connection_id;
    let generation = channel.report_generation;
    let mut attempts = 0_u32;
    loop {
        attempts = attempts.saturating_add(1);
        let mut pairs: BTreeSet<(String, String)> = scopes.iter().cloned().collect();
        let mut messages = Vec::new();
        let mut reload = false;
        while let Some((provider, account)) = pairs.pop_first() {
            let Some(before) =
                registry.legacy_control_channel_for_connection(machine, connection_id)
            else {
                return Ok(());
            };
            if before.report_generation != generation {
                return Ok(());
            }
            let Some(revision) = registry.report_pair_dirty_revision(
                machine,
                connection_id,
                generation,
                &provider,
                &account,
            ) else {
                return Ok(());
            };
            let Some(meta) = registry.reserve_snapshot_order(
                machine,
                connection_id,
                generation,
                &provider,
                &account,
            ) else {
                return Ok(());
            };
            let stored = limits::stored_provider(pool, &provider, &account).await?;
            let Some(fresh) =
                registry.legacy_control_channel_for_connection(machine, connection_id)
            else {
                return Ok(());
            };
            if fresh.report_generation != generation {
                return Ok(());
            }
            if legacy_go_awaiting_status(&fresh, &provider) {
                continue;
            }
            let mut conn = pool.acquire().await?;
            if !limits::legacy_limits_address_allowed_inner(
                &mut conn, machine, &provider, &account, &fresh, true,
            )
            .await?
            {
                continue;
            }
            drop(conn);
            let message = snapshot_message(
                &provider,
                &account,
                stored.as_ref(),
                registry.clock_offset(machine),
            );
            if message.encoded_len() > MAX_MESSAGE_BYTES {
                tracing::debug!(
                    kind = "limits_snapshot_dropped",
                    provider = %provider,
                    machine_id = %machine,
                    "limits snapshot exceeds the message bound"
                );
                continue;
            }
            match registry.commit_report_pair_load(
                machine,
                connection_id,
                generation,
                &provider,
                &account,
                revision,
            ) {
                crate::session::SnapshotLoad::Current => messages.push((meta, message)),
                crate::session::SnapshotLoad::Dirty => {
                    reload = true;
                    break;
                }
                crate::session::SnapshotLoad::Stale => return Ok(()),
            }
        }
        if reload {
            if attempts >= 16 {
                return Err(sqlx::Error::Protocol(
                    "limits snapshot reload still dirty".into(),
                ));
            }
            continue;
        }
        match registry
            .finish_report_scope_update_and_send(
                machine,
                connection_id,
                generation,
                &scopes,
                messages,
            )
            .await
        {
            crate::session::SnapshotFinish::Sent(_) => return Ok(()),
            crate::session::SnapshotFinish::Stale => return Ok(()),
            crate::session::SnapshotFinish::Dirty(_) => {
                if attempts >= 16 {
                    return Err(sqlx::Error::Protocol(
                        "limits snapshot reload still dirty".into(),
                    ));
                }
            }
        }
    }
}

/// Повторная выдача потерянного под давлением снимка: только для той же пары и
/// поколения отчёта, с ограниченной попыткой на один проход задачи.
pub(crate) async fn push_retry_snapshots(
    pool: &PgPool,
    registry: &Registry,
    machine: Uuid,
    connection_id: Uuid,
) -> Result<(), sqlx::Error> {
    let Some((generation, pairs)) = registry.take_snapshot_retry_targets(machine, connection_id)
    else {
        return Ok(());
    };
    for (provider, account) in pairs {
        let Some(channel) = registry.legacy_control_channel_for_connection(machine, connection_id)
        else {
            break;
        };
        if channel.report_generation != generation {
            break;
        }
        if channel.report_apply_pending || channel.report_sync_pending {
            registry.note_snapshot_retry(machine, connection_id, generation, &provider, &account);
            continue;
        }
        if legacy_go_awaiting_status(&channel, &provider) {
            continue;
        }
        let Some(meta) = registry.reserve_snapshot_order(
            machine,
            connection_id,
            generation,
            &provider,
            &account,
        ) else {
            break;
        };
        let stored = limits::stored_provider(pool, &provider, &account).await?;
        let Some(fresh) = registry.legacy_control_channel_for_connection(machine, connection_id)
        else {
            break;
        };
        if fresh.report_generation != generation {
            break;
        }
        if fresh.report_apply_pending || fresh.report_sync_pending {
            registry.note_snapshot_retry(machine, connection_id, generation, &provider, &account);
            continue;
        }
        if legacy_go_awaiting_status(&fresh, &provider) {
            continue;
        }
        let mut conn = pool.acquire().await?;
        if !limits::legacy_limits_address_allowed_inner(
            &mut conn, machine, &provider, &account, &fresh, false,
        )
        .await?
        {
            continue;
        }
        drop(conn);
        let message = snapshot_message(
            &provider,
            &account,
            stored.as_ref(),
            registry.clock_offset(machine),
        );
        if message.encoded_len() > MAX_MESSAGE_BYTES {
            continue;
        }
        match registry.try_enqueue_snapshot_ordered(
            machine,
            connection_id,
            meta,
            &provider,
            &account,
            message,
        ) {
            crate::session::SnapshotEnqueue::Sent => {}
            crate::session::SnapshotEnqueue::Full => {
                registry.note_snapshot_retry(
                    machine,
                    connection_id,
                    generation,
                    &provider,
                    &account,
                );
            }
            crate::session::SnapshotEnqueue::Stale => {}
        }
    }
    Ok(())
}

/// Последний фильтр и отправка старого запроса опроса после резервирования
/// очереди и захвата интервала частоты.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn dispatch_poll_limits(
    pool: &PgPool,
    registry: &Registry,
    channel: LegacyControlChannel,
    provider: &str,
    account: &str,
    owner_refresh: bool,
    min_interval: Duration,
    now: DateTime<Utc>,
    direct_requested: bool,
) -> Result<crate::crunch::PollRequest, sqlx::Error> {
    use crate::crunch::PollRequest;
    let account = if account.is_empty() {
        canterlot_proto::limits::OWNER_ACCOUNT
    } else {
        account
    };
    let Ok(permit) = channel.sender.try_reserve() else {
        return Ok(if direct_requested {
            PollRequest::Sent
        } else {
            PollRequest::NoMachine
        });
    };
    let Some(meta) = registry.reserve_poll_order(
        channel.machine_id,
        channel.incarnation,
        channel.report_generation,
        provider,
        account,
        now,
    ) else {
        return Ok(if direct_requested {
            PollRequest::Sent
        } else {
            PollRequest::NoMachine
        });
    };
    let interval = TimeDelta::from_std(min_interval)
        .map_err(|_| sqlx::Error::InvalidArgument("duration out of range".into()))?;
    let mut tx = crate::db::begin(pool).await?;
    let claimed: Option<String> = sqlx::query_scalar("insert into limit_polls(provider,account,last_requested_at) values($1,$4,$2) on conflict(provider,account) do update set last_requested_at=excluded.last_requested_at where limit_polls.last_requested_at <= $3 returning provider")
        .bind(provider)
        .bind(now)
        .bind(now - interval)
        .bind(account)
        .fetch_optional(&mut *tx)
        .await?;
    if claimed.is_none() {
        tx.rollback().await?;
        return Ok(if direct_requested {
            PollRequest::Sent
        } else {
            PollRequest::Throttled
        });
    }
    let allowed = limits::legacy_queued_channel_allowed_in_tx(
        &mut tx,
        registry,
        channel.machine_id,
        channel.connection_id,
        channel.incarnation,
        provider,
        account,
    )
    .await?;
    if !allowed
        || !registry.poll_order_current(
            channel.machine_id,
            channel.incarnation,
            meta,
            provider,
            account,
        )
    {
        tx.rollback().await?;
        return Ok(if direct_requested {
            PollRequest::Sent
        } else {
            PollRequest::NoMachine
        });
    }
    tx.commit().await?;
    let command = ControlDown {
        msg: Some(control_down::Msg::PollLimits(PollLimits {
            provider: provider.into(),
            owner_refresh,
            account: account.into(),
        })),
    };
    if !registry.send_reserved_poll(
        channel.machine_id,
        channel.incarnation,
        meta,
        provider,
        account,
        permit,
        command,
    ) {
        if let Err(error) = limits::release_poll_claim(pool, provider, account, now).await {
            tracing::warn!(
                kind = "poll_claim_release_failed",
                provider,
                account,
                error = %crate::dberr::describe(&error),
                "stale poll reservation release failed"
            );
        }
        return Ok(if direct_requested {
            PollRequest::Sent
        } else {
            PollRequest::NoMachine
        });
    }
    Ok(PollRequest::Sent)
}
