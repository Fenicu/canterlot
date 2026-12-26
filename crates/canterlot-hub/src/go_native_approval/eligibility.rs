use canterlot_proto::worker::v1::GoNativeExecutionBinding;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Postgres, Transaction};

use super::{
    ApprovalError, ExecutionControl, ExecutionMeasurement, ExecutionProof, prove_execution_in_tx,
};
use crate::config::LimitsConfig;
use crate::go_accounts;
use crate::go_usage::{self, PublishedSnapshot};
use crate::limits::Window;
use crate::limits_forecast::{self, Forecast, RESET_TOLERANCE, Reading};
use crate::quota_lifecycle::{self, FreeBlockFacts, HeadroomFacts};
use crate::quota_turns::{self, TurnWorkload};
use crate::session::Registry;
use crate::session_tools::go_selection::{
    EffectiveThresholds, ForecastVerdict, Freshness, HardAccessBlock, PaidWindows, WindowReading,
    WindowStatus,
};
use crate::session_tools::routing::DEFAULT_EXPECTED_MINUTES;

#[derive(Debug)]
pub enum NewOperationDecision {
    Free(ExecutionProof),
    Paid {
        proof: ExecutionProof,
        facts: Box<PaidOperationFacts>,
    },
    Denied(NewOperationDenial),
}

#[derive(Debug)]
pub enum NewOperationDenial {
    ProofUnavailable,
    HardAccess(HardAccessBlock),
    FreeBlocked(FreeBlockFacts),
    PaidHardHold,
    ReserveActive,
    InvalidThreshold,
    ForecastBlocked {
        window: Window,
        facts: Box<PaidOperationFacts>,
    },
    NonPositiveHeadroom(Box<PaidOperationFacts>),
}

#[derive(Debug)]
pub struct PaidOperationFacts {
    pub thresholds: EffectiveThresholds,
    pub windows: PaidWindows,
    /// Порядок окон: пять часов, неделя, месяц.
    pub forecasts: [Option<Forecast>; 3],
    pub workload: TurnWorkload,
    pub headroom: HeadroomFacts,
}

/// Проверить запас на одну новую операцию в транзакции READ COMMITTED.
/// Вызывать до любых замков машины, пары и очереди. Замки доказательства
/// удерживаются до фиксации вызывающего, включая запись нового назначения.
/// Факты действуют внутри этой транзакции и не заменяют допуск участника,
/// регистрацию команды, проверку перед выдачей или учёт завершения.
pub async fn check_new_operation_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    proposed: &GoNativeExecutionBinding,
    limits: &LimitsConfig,
) -> Result<NewOperationDecision, ApprovalError> {
    let Some(proof) = prove_execution_in_tx(tx, registry, control, proposed, limits).await? else {
        return Ok(NewOperationDecision::Denied(
            NewOperationDenial::ProofUnavailable,
        ));
    };
    check_proved_operation_in_tx(tx, control, proposed, proof, PaidProjection::NewTurn).await
}

pub(super) enum PaidProjection {
    NewTurn,
    // Существующее платное назначение уже входит в нагрузку. Запуск без
    // назначения также не создаёт новый ход.
    CurrentWorkload,
}
pub(super) async fn check_proved_operation_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    control: ExecutionControl,
    proposed: &GoNativeExecutionBinding,
    proof: ExecutionProof,
    projection: PaidProjection,
) -> Result<NewOperationDecision, ApprovalError> {
    use NewOperationDecision::Denied;
    use NewOperationDenial as Denial;

    let scope = control.scope();
    let account = &proposed.usage_source;
    let now = proof.checked_at;
    let state = go_usage::load_poll_state_in_tx(tx, scope.owner, account).await?;
    if let Some(block) = go_accounts::hard_access_block_from_state(state.as_ref()) {
        return Ok(Denied(Denial::HardAccess(block)));
    }
    let ExecutionMeasurement::Paid(snapshot) = &proof.measurement else {
        let block = quota_lifecycle::native_pair_free_block_facts_in_tx(
            tx,
            scope.owner,
            scope.machine,
            &proposed.harness,
            &proposed.model,
            account,
            now,
        )
        .await?;
        return Ok(if block.blocked || block.ambiguous_legacy {
            Denied(Denial::FreeBlocked(block))
        } else {
            NewOperationDecision::Free(proof)
        });
    };
    let pair = &snapshot.pair;
    if quota_lifecycle::paid_hard_hold_active_in_tx(tx, scope.owner, pair, now).await? {
        return Ok(Denied(Denial::PaidHardHold));
    }
    let reserve: Option<bool> = sqlx::query_scalar(
        "select weekly_reserve_active from provider_limits where provider=$1 and account=$2",
    )
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_optional(&mut **tx)
    .await?;
    if reserve == Some(true) {
        return Ok(Denied(Denial::ReserveActive));
    }
    let (thresholds, turn_cost) = go_accounts::load_choice_admission_in_tx(tx, scope.owner).await?;
    let workload = quota_turns::turn_workload_in_tx(tx, scope.owner, pair).await?;
    let forecasts = load_native_forecasts(tx, &proof, snapshot, proposed.account_revision).await?;
    let thresholds_by_window = [thresholds.five_hour, thresholds.weekly, thresholds.monthly];
    let readings = [&snapshot.rolling, &snapshot.weekly, &snapshot.monthly];
    let [five_hour, weekly, monthly] = std::array::from_fn(|index| {
        let window = readings[index];
        let used_percent = f64::from(window.percent);
        Some(WindowReading {
            used_percent,
            freshness: Freshness::Fresh,
            status: WindowStatus::Ok,
            forecast: quota_lifecycle::forecast_verdict(
                forecasts[index].clone(),
                used_percent,
                window.resets_at,
                thresholds_by_window[index],
                DEFAULT_EXPECTED_MINUTES,
                now,
            ),
        })
    });
    let windows = PaidWindows {
        five_hour,
        weekly,
        monthly,
    };
    let Some(mut headroom) =
        quota_lifecycle::headroom_facts(thresholds, &windows, workload, turn_cost)
    else {
        return Ok(Denied(Denial::InvalidThreshold));
    };
    if matches!(projection, PaidProjection::CurrentWorkload) {
        headroom.score =
            headroom.margin - f64::from(headroom.turn_cost) * headroom.unobserved as f64;
        headroom.positive = headroom.score > 0.0;
    }
    let forecast_blocked = [
        (Window::FiveHour, windows.five_hour.as_ref()),
        (Window::Weekly, windows.weekly.as_ref()),
        (Window::Monthly, windows.monthly.as_ref()),
    ]
    .into_iter()
    .find_map(|(window, reading)| {
        reading
            .is_some_and(|reading| matches!(reading.forecast, ForecastVerdict::Blocked { .. }))
            .then_some(window)
    });
    let facts = Box::new(PaidOperationFacts {
        thresholds,
        windows,
        forecasts,
        workload,
        headroom,
    });
    Ok(if let Some(window) = forecast_blocked {
        Denied(Denial::ForecastBlocked { window, facts })
    } else if !facts.headroom.positive {
        Denied(Denial::NonPositiveHeadroom(facts))
    } else {
        NewOperationDecision::Paid { proof, facts }
    })
}

async fn load_native_forecasts(
    conn: &mut PgConnection,
    proof: &ExecutionProof,
    current: &PublishedSnapshot,
    source_revision: i64,
) -> Result<[Option<Forecast>; 3], sqlx::Error> {
    let windows = [&current.rolling, &current.weekly, &current.monthly];
    let resets = windows.map(|window| window.resets_at);
    let attempt = i64::try_from(current.attempt)
        .map_err(|_| sqlx::Error::Protocol("invalid go usage attempt".into()))?;
    // История ограничена текущей активацией и совпадающим окном. Время
    // воркера задаёт темп только после проверки порядка попыток и времён хаба.
    let rows: Vec<(i32, i32, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
        "select w.idx, w.percent, w.resets_at, s.worker_fetched_at
           from go_usage_snapshots s
           join quota_pair_lifecycle l using (owner_id, provider, account)
           cross join lateral (values
               (1,s.rolling_percent,s.rolling_resets_at),
               (2,s.weekly_percent,s.weekly_resets_at),
               (3,s.monthly_percent,s.monthly_resets_at)
           ) w(idx,percent,resets_at)
          where s.owner_id=$1 and s.provider=$2 and s.account=$3
            and s.poll_kind='named' and l.mode='named'
            and s.activation_epoch=$4 and l.activation_epoch=$4
            and s.confirmation_id=$5 and l.confirmation_id=$5
            and s.source_machine_id=$6 and l.polling_machine_id=$6
            and s.profile_id=$7 and s.binding_revision=$8
            and s.source_revision=$9 and s.restore_generation=$10
            and s.attempt > l.activation_attempt_floor and s.attempt < $11
            and s.hub_started_at >= l.activation_established_at
            and s.hub_started_at <= s.hub_received_at and s.hub_received_at <= $12
            and s.worker_fetched_at < $13
            and s.worker_fetched_at between
                s.hub_started_at - $14 * interval '1 second'
                and s.hub_received_at + $14 * interval '1 second'
            and w.resets_at between
                ($15::timestamptz[])[w.idx] - $16 * interval '1 second'
                and ($15::timestamptz[])[w.idx] + $16 * interval '1 second'
          order by s.attempt",
    )
    .bind(current.owner_id)
    .bind(&current.pair.subscription)
    .bind(&current.pair.account)
    .bind(proof.activation_epoch)
    .bind(proof.confirmation_id)
    .bind(current.machine_id)
    .bind(current.profile_id)
    .bind(current.binding_revision)
    .bind(source_revision)
    .bind(current.restore_generation)
    .bind(attempt)
    .bind(current.hub_started_at)
    .bind(current.worker_fetched_at)
    .bind(go_usage::GO_POLL_CLOCK_SKEW_SECS as f64)
    .bind(&resets[..])
    .bind(RESET_TOLERANCE.num_seconds() as f64)
    .fetch_all(conn)
    .await?;
    let mut history: [Vec<Reading>; 3] = Default::default();
    for (index, percent, resets_at, observed_at) in rows {
        history[(index - 1) as usize].push(Reading {
            used_permille: u16::try_from(percent)
                .map_err(|_| sqlx::Error::Protocol("invalid go usage percent".into()))?
                * 10,
            resets_at: Some(resets_at),
            observed_at,
        });
    }
    Ok(std::array::from_fn(|index| {
        let window = [Window::FiveHour, Window::Weekly, Window::Monthly][index];
        let reading = Reading {
            used_permille: u16::from(windows[index].percent) * 10,
            resets_at: Some(resets[index]),
            observed_at: current.worker_fetched_at,
        };
        limits_forecast::forecast(window, reading, &history[index], proof.checked_at)
    }))
}
