use canterlot_proto::worker::v1::GoNativeExecutionBinding;
use sqlx::{PgConnection, Postgres, Transaction};

use super::{
    ApprovalError, ExecutionControl, ExecutionMeasurement, ExecutionProof, prove_execution_in_tx,
};
use crate::config::LimitsConfig;
use crate::go_accounts;
use crate::go_sources::subscription_readings::{HistoryAnchor, forecast_windows};
use crate::go_usage::{self, PublishedSnapshot};
use crate::limits::Window;
use crate::limits_forecast::Forecast;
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
    check_new_turn_in_tx(
        tx,
        registry,
        control,
        proposed,
        limits,
        DEFAULT_EXPECTED_MINUTES,
    )
    .await
}

pub(super) async fn check_new_turn_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    registry: &Registry,
    control: ExecutionControl,
    proposed: &GoNativeExecutionBinding,
    limits: &LimitsConfig,
    expected_minutes: i64,
) -> Result<NewOperationDecision, ApprovalError> {
    let Some(proof) = prove_execution_in_tx(tx, registry, control, proposed, limits).await? else {
        return Ok(NewOperationDecision::Denied(
            NewOperationDenial::ProofUnavailable,
        ));
    };
    check_proved_operation_in_tx(
        tx,
        control,
        proposed,
        proof,
        PaidProjection::NewTurn,
        expected_minutes,
        None,
    )
    .await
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
    expected_minutes: i64,
    auto_limits: Option<&LimitsConfig>,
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
    let (mut thresholds, turn_cost) =
        go_accounts::load_choice_admission_in_tx(tx, scope.owner).await?;
    // Для Авто прогноз и запас считают до начала резерва. Флаг уже
    // действующего удержания выше остаётся отдельным запретом.
    if let Some(limits) = auto_limits
        && let Some(boundary) = crate::limit_settings::effective(tx, scope.owner, limits)
            .await?
            .reserve_threshold_permille()
    {
        thresholds.weekly = thresholds.weekly.min(f64::from(boundary) / 10.0);
    }
    let workload = quota_turns::native_workload_in_tx(tx, scope.owner, pair).await?;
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
                expected_minutes,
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
    let anchor = HistoryAnchor {
        owner_id: current.owner_id,
        provider: &current.pair.subscription,
        account: &current.pair.account,
        activation_epoch: proof.activation_epoch,
        confirmation_id: proof.confirmation_id,
        machine_id: current.machine_id,
        profile_id: current.profile_id,
        binding_revision: current.binding_revision,
        source_revision,
        restore_generation: current.restore_generation,
        attempt: i64::try_from(current.attempt)
            .map_err(|_| sqlx::Error::Protocol("invalid go usage attempt".into()))?,
        started_at: current.hub_started_at,
        fetched_at: current.worker_fetched_at,
    };
    forecast_windows(
        conn,
        &anchor,
        [
            Some(&current.rolling),
            Some(&current.weekly),
            Some(&current.monthly),
        ],
        proof.checked_at,
    )
    .await
}
