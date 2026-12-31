//! Жизненный цикл пары OpenCode Go: режим источника, подтверждённый перевод
//! старого входа, перенос бесплатного запрета, проверка сброса после реального
//! отказа и явные факты допуска/запаса для выбора аккаунта.
//!
//! Все функции работают в транзакции вызывающего. Старые пары и `owner` без
//! явной строки режима остаются на прежнем канале; прямые снимки 0202 не
//! дублируются здесь второй таблицей привязок.

use std::time::Duration as StdDuration;

use canterlot_proto::limits::valid_account;
use chrono::{DateTime, Duration, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::free_tier;
use crate::go_usage::{self, WindowStatus};
use crate::limits::Window;
use crate::quota_identity::QuotaPair;
use crate::session_tools::go_selection;

pub(crate) mod source_pair_evidence;

pub const GO_SUBSCRIPTION: &str = "opencode";

#[derive(Debug, thiserror::Error)]
pub enum QuotaLifecycleError {
    #[error("invalid quota lifecycle request: {0}")]
    Invalid(&'static str),
    #[error("quota pair conversion conflict: {0}")]
    Conflict(&'static str),
    #[error("named pair has no successful direct poll snapshot")]
    NoSuccessfulPoll,
    #[error("legacy free block mapping is ambiguous")]
    AmbiguousLegacyFree,
    #[error("direct poll snapshot is not current: {0}")]
    SnapshotRejected(&'static str),
    #[error("pair confirmation is stale: {0}")]
    ConfirmationStale(&'static str),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// Режим источника пары. Отсутствие строки жизненного цикла — прежний канал.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairSourceMode {
    Legacy,
    Named,
}

impl PairSourceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Named => "named",
        }
    }
}

/// Режим источника под замком пары (или по чтению в транзакции вызывающего).
pub async fn pair_source_mode_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<PairSourceMode, sqlx::Error> {
    if owner_id.is_nil() || provider != GO_SUBSCRIPTION || !valid_account(account) {
        return Ok(PairSourceMode::Legacy);
    }
    let mode: Option<String> = sqlx::query_scalar(
        "select mode from quota_pair_lifecycle
          where owner_id=$1 and provider=$2 and account=$3",
    )
    .bind(owner_id)
    .bind(provider)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match mode.as_deref() {
        Some("named") => PairSourceMode::Named,
        _ => PairSourceMode::Legacy,
    })
}

pub async fn is_named_pair_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<bool, sqlx::Error> {
    Ok(pair_source_mode_in_tx(conn, owner_id, provider, account).await? == PairSourceMode::Named)
}

/// Явная старая область, которую владелец подтвердил как ту же реальную
/// подписку. Без неё бесплатный запрет не угадывается.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyFreeScope {
    pub machine_id: Uuid,
    pub harness: String,
}

/// Точные ревизии и свидетельство, с которыми владелец видел предпросмотр.
/// Проверяются под замками пары до необратимого переключения.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct PairConfirmationExpectation {
    pub source_profile_id: Option<Uuid>,
    pub source_binding_revision: Option<Uuid>,
    pub source_account_revision: Option<i64>,
    pub snapshot_attempt: Option<u64>,
    pub snapshot_hub_started_at: Option<DateTime<Utc>>,
    pub lifecycle_updated_at: Option<DateTime<Utc>>,
    pub launches: Option<Vec<CatalogExpectation>>,
    pub permission_revision: Option<i64>,
    pub turn_cost_revision: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogExpectation {
    pub harness: String,
    pub generation: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConversionConfirmation {
    pub confirmation_id: Uuid,
    pub polling_machine_id: Uuid,
    pub legacy_scopes: Vec<LegacyFreeScope>,
    pub expected: Option<PairConfirmationExpectation>,
}

/// Явное подтверждение новой именованной пары, не связанной со старым входом.
/// Она не занимает старую область и не переносит её бесплатный запрет.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FreshPairConfirmation {
    pub confirmation_id: Uuid,
    pub polling_machine_id: Uuid,
    pub expected: Option<PairConfirmationExpectation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversionOutcome {
    Confirmed { copied_free_blocks: usize },
    Replayed,
}

/// Подтверждённый перевод старой подписки в именованную пару. Выполняется одной
/// транзакцией только после первого успешного прямого опроса: режим меняется
/// атомарно, старые области закрепляются за парой, активный legacy-запрет
/// копируется в её учётную запись. Другие пары, старые удержания и очереди не
/// переписываются.
/// Причина, по которой последний успешный прямой снимок нельзя считать текущим.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapshotReject {
    Missing,
    SourceMissing,
    SourceMismatch,
    NotLatestSuccess,
    SupersedingFailure,
    FutureTimestamp,
    StaleAge,
    WindowNotOk,
    WindowExpired,
}

impl SnapshotReject {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "snapshot_missing",
            Self::SourceMissing => "source_missing",
            Self::SourceMismatch => "snapshot_source_mismatch",
            Self::NotLatestSuccess => "snapshot_not_latest_success",
            Self::SupersedingFailure => "snapshot_superseded_by_failure",
            Self::FutureTimestamp => "snapshot_future",
            Self::StaleAge => "snapshot_stale",
            Self::WindowNotOk => "snapshot_window_not_ok",
            Self::WindowExpired => "snapshot_window_expired",
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CurrentGoSnapshot {
    pub snapshot: go_usage::PublishedSnapshot,
    pub state: go_usage::PollState,
}

/// Единая строгая проверка текущего успешного снимка Go для перехода,
/// допуска платного выбора и настоящего пробуждения после отказа. Снимок
/// обязан быть последним успехом текущего источника по паре, не перекрыт
/// последующей ошибкой, не старше допустимого возраста, а все три окна —
/// `ok` ниже предела с ещё не наступившим сроком сброса. Ожидающий опрос
/// (`pending_refresh`) не является ошибкой.
pub(crate) async fn current_go_snapshot_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    now: DateTime<Utc>,
    max_age: StdDuration,
) -> Result<Result<CurrentGoSnapshot, SnapshotReject>, sqlx::Error> {
    if owner_id.is_nil() || !valid_account(account) {
        return Err(sqlx::Error::InvalidArgument(
            "invalid current snapshot pair".into(),
        ));
    }
    let Some(state) = go_usage::load_poll_state_in_tx(&mut *conn, owner_id, account).await? else {
        return Ok(Err(SnapshotReject::Missing));
    };
    let Some(source) = state.source else {
        return Ok(Err(SnapshotReject::SourceMissing));
    };
    let Some(snapshot) =
        go_usage::load_latest_snapshot_in_tx(&mut *conn, owner_id, account).await?
    else {
        return Ok(Err(SnapshotReject::Missing));
    };
    if snapshot.machine_id != source.machine_id
        || snapshot.profile_id != source.profile_id
        || snapshot.binding_revision != source.binding_revision
    {
        return Ok(Err(SnapshotReject::SourceMismatch));
    }
    if state.last_success_attempt != Some(snapshot.attempt)
        || snapshot.attempt == 0
        || snapshot.attempt > state.latest_attempt
    {
        return Ok(Err(SnapshotReject::NotLatestSuccess));
    }
    if state
        .last_failure
        .as_ref()
        .is_some_and(|failure| failure.attempt >= snapshot.attempt)
    {
        return Ok(Err(SnapshotReject::SupersedingFailure));
    }
    if snapshot.hub_started_at > now || snapshot.hub_received_at > now {
        return Ok(Err(SnapshotReject::FutureTimestamp));
    }
    let age = now.signed_duration_since(snapshot.hub_started_at);
    if age < Duration::zero() {
        return Ok(Err(SnapshotReject::FutureTimestamp));
    }
    match age.to_std() {
        Ok(age) if age <= max_age => {}
        _ => return Ok(Err(SnapshotReject::StaleAge)),
    }
    for window in [&snapshot.rolling, &snapshot.weekly, &snapshot.monthly] {
        if window.status != WindowStatus::Ok || window.percent >= 100 {
            return Ok(Err(SnapshotReject::WindowNotOk));
        }
        if window.resets_at <= now {
            return Ok(Err(SnapshotReject::WindowExpired));
        }
    }
    Ok(Ok(CurrentGoSnapshot { snapshot, state }))
}

pub(crate) fn snapshot_max_age(limits: &crate::config::LimitsConfig) -> StdDuration {
    limits.stale_after.min(StdDuration::from_secs(5 * 60))
}

pub async fn legacy_go_scopes_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
) -> Result<Vec<LegacyFreeScope>, sqlx::Error> {
    if owner_id.is_nil() || !valid_account(account) {
        return Ok(Vec::new());
    }
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "select h.machine_id, h.harness
           from machine_harnesses h
           join machines m on m.id=h.machine_id
          where m.owner_id=$1 and h.account=$2
            and (
              h.provider='opencode'
              or exists(
                select 1 from jsonb_array_elements(h.models) model
                 where model->>'id' like 'opencode-go/%'
              )
            )
          order by h.machine_id, h.harness collate \"C\"",
    )
    .bind(owner_id)
    .bind(account)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(machine_id, harness)| LegacyFreeScope {
            machine_id,
            harness,
        })
        .collect())
}

fn sorted_scopes(scopes: &[LegacyFreeScope]) -> Vec<(Uuid, String)> {
    let mut out: Vec<(Uuid, String)> = scopes
        .iter()
        .map(|scope| (scope.machine_id, scope.harness.clone()))
        .collect();
    out.sort_by(|left, right| {
        left.0
            .as_bytes()
            .cmp(right.0.as_bytes())
            .then_with(|| left.1.as_bytes().cmp(right.1.as_bytes()))
    });
    out.dedup();
    out
}

async fn validate_declared_source_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    polling_machine_id: Uuid,
    expected: Option<&PairConfirmationExpectation>,
) -> Result<Option<(Uuid, Uuid, Uuid, i64)>, QuotaLifecycleError> {
    let rows: Vec<(Uuid, Uuid, Uuid, String, i64)> = sqlx::query_as(
        "select s.machine_id, s.profile_id, s.binding_revision, s.source_state, s.account_revision
           from go_profile_sources s
           join machines m on m.id=s.machine_id
          where m.owner_id=$1 and s.account=$2
          order by s.machine_id",
    )
    .bind(owner_id)
    .bind(account)
    .fetch_all(&mut *conn)
    .await?;
    if rows.len() > 1 {
        return Err(QuotaLifecycleError::Conflict("source_conflict"));
    }
    if rows.is_empty() {
        if expected
            .is_some_and(|e| e.source_profile_id.is_some() || e.source_binding_revision.is_some())
        {
            return Err(QuotaLifecycleError::ConfirmationStale("source_missing"));
        }
        return Ok(None);
    }
    let (machine_id, profile_id, binding_revision, state, account_revision) = &rows[0];
    if *machine_id != polling_machine_id {
        return Err(QuotaLifecycleError::Conflict("polling_machine"));
    }
    if state != "ready" {
        return Err(QuotaLifecycleError::Conflict("source_not_ready"));
    }
    if let Some(expected) = expected
        && (expected
            .source_profile_id
            .is_some_and(|value| value != *profile_id)
            || expected
                .source_binding_revision
                .is_some_and(|value| value != *binding_revision)
            || expected
                .source_account_revision
                .is_some_and(|value| value != *account_revision))
    {
        return Err(QuotaLifecycleError::ConfirmationStale("source_revision"));
    }
    Ok(Some((
        *machine_id,
        *profile_id,
        *binding_revision,
        *account_revision,
    )))
}

async fn validate_lifecycle_expectation_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    account: &str,
    expected: Option<&PairConfirmationExpectation>,
) -> Result<(), QuotaLifecycleError> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let current: Option<DateTime<Utc>> = sqlx::query_scalar(
        "select updated_at from quota_pair_lifecycle
          where owner_id=$1 and provider=$2 and account=$3 and mode='legacy'",
    )
    .bind(owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    if expected.lifecycle_updated_at != current {
        // Для пакетного создания предпросмотр фиксирует отсутствие строки (None);
        // отличие значит, что режим пары уже изменили.
        if current.is_some() || expected.lifecycle_updated_at.is_some() {
            return Err(QuotaLifecycleError::ConfirmationStale("lifecycle"));
        }
    }
    if let Some(expected_launches) = &expected.launches {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "select l.harness, l.catalog_generation
               from go_launch_declarations l
               join machines m on m.id=l.machine_id
              where m.owner_id=$1 and l.account=$2
              order by l.harness collate \"C\"",
        )
        .bind(owner_id)
        .bind(account)
        .fetch_all(&mut *conn)
        .await?;
        let current: Vec<CatalogExpectation> = rows
            .into_iter()
            .map(|(harness, generation)| CatalogExpectation {
                harness,
                generation,
            })
            .collect();
        if &current != expected_launches {
            return Err(QuotaLifecycleError::ConfirmationStale("catalog"));
        }
    }
    if let Some(revision) = expected.permission_revision {
        let current =
            crate::go_policy::load_account_permissions_in_tx(&mut *conn, owner_id, account)
                .await
                .map_err(|_| QuotaLifecycleError::ConfirmationStale("permissions"))?;
        if current.revision != revision {
            return Err(QuotaLifecycleError::ConfirmationStale("permissions"));
        }
    }
    if let Some(revision) = expected.turn_cost_revision {
        let current = crate::go_policy::load_turn_cost_in_tx(&mut *conn, owner_id)
            .await
            .map_err(|_| QuotaLifecycleError::ConfirmationStale("turn_cost"))?;
        if current.revision != revision {
            return Err(QuotaLifecycleError::ConfirmationStale("turn_cost"));
        }
    }
    Ok(())
}

type LegacyAffectedChat = (Uuid, String, Uuid, String, String, String, Option<String>);

/// Затронутые старые чаты выбранной пары: без именованных привязок
/// `go_chat_bindings`, включая ожидающую смену модели, исторические чаты и
/// ручные правила на эту пару.
pub(crate) async fn legacy_go_affected_chats_with_snapshot_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    scopes: &[LegacyFreeScope],
    snapshot: &crate::quota_identity::QuotaSnapshot,
) -> Result<Vec<(Uuid, String, Uuid, String, String)>, sqlx::Error> {
    let manual_scopes: Vec<(Uuid, String)> = sqlx::query_as(
        "select machine_id, harness from quota_binding_overrides
          where owner_id=$1 and target_kind='pair' and target_subscription=$2
            and target_account=$3
          order by machine_id, harness",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_all(&mut *conn)
    .await?;
    let mut all_scopes: Vec<(Uuid, String)> = scopes
        .iter()
        .map(|scope| (scope.machine_id, scope.harness.clone()))
        .chain(manual_scopes.iter().cloned())
        .collect();
    all_scopes.sort();
    all_scopes.dedup();
    if all_scopes.is_empty() {
        return Ok(Vec::new());
    }
    let manual_machines: Vec<Uuid> = manual_scopes.iter().map(|s| s.0).collect();
    let manual_harnesses: Vec<String> = manual_scopes.iter().map(|s| s.1.clone()).collect();
    let mut conversations: Vec<LegacyAffectedChat> = sqlx::query_as(
        "select c.id, c.title, c.machine_id, c.harness,
                coalesce(nullif(c.pending_settings->>'model',''), c.model),
                c.model,
                c.pending_settings->>'model'
           from conversations c
          where c.owner_id=$1
            and not exists(select 1 from go_chat_bindings b where b.conversation_id=c.id)
            and exists(
              select 1 from unnest($2::uuid[], $3::text[]) s(machine_id, harness)
               where s.machine_id=c.machine_id and s.harness=c.harness)
            and (
              exists(
                select 1 from unnest($4::uuid[], $5::text[]) m(machine_id, harness)
                 where m.machine_id=c.machine_id and m.harness=c.harness)
              or c.model like 'opencode-go/%'
              or coalesce(c.pending_settings->>'model','') like 'opencode-go/%'
              or exists(
                select 1 from machine_harnesses h
                 where h.machine_id=c.machine_id and h.harness=c.harness
                   and h.account=$6)
            )
          order by c.created_at, c.id",
    )
    .bind(owner_id)
    .bind(all_scopes.iter().map(|s| s.0).collect::<Vec<_>>())
    .bind(all_scopes.iter().map(|s| s.1.clone()).collect::<Vec<_>>())
    .bind(&manual_machines)
    .bind(&manual_harnesses)
    .bind(&pair.account)
    .fetch_all(&mut *conn)
    .await?;
    let mut affected = Vec::new();
    for (id, title, machine_id, harness, model, current_model, pending_model) in
        conversations.drain(..)
    {
        let pending = pending_model
            .as_deref()
            .is_some_and(|value| !value.is_empty());
        // Текущий ход и ожидающая смена могут относиться к разным парам:
        // проверяем обе модели, иначе живой старый ход теряется при смене на не-Go.
        let current = crate::limits_exemption::resolve_command_from_snapshot(
            snapshot,
            owner_id,
            machine_id,
            &harness,
            &current_model,
            false,
        );
        let next = crate::limits_exemption::resolve_command_from_snapshot(
            snapshot, owner_id, machine_id, &harness, &model, pending,
        );
        if current.pair() == Some(pair) || (pending && next.pair() == Some(pair)) {
            affected.push((id, title, machine_id, harness, model));
        }
    }
    Ok(affected)
}

pub(crate) async fn legacy_go_affected_chats_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    scopes: &[LegacyFreeScope],
) -> Result<Vec<(Uuid, String, Uuid, String, String)>, sqlx::Error> {
    let snapshot = crate::quota_snapshot::load_snapshot_in_tx(&mut *conn, owner_id).await?;
    legacy_go_affected_chats_with_snapshot_in_tx(conn, owner_id, pair, scopes, &snapshot).await
}

/// Затронутые старые расписания: цель на затронутый чат либо новая сессия,
/// чей исполнитель/маршрут разрешается в ту же старую пару. Именованные
/// расписания (с явным go_intent) этим путём не переписываются.
pub(crate) async fn legacy_go_affected_schedules_with_snapshot_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    scopes: &[LegacyFreeScope],
    affected_chats: &[Uuid],
    snapshot: &crate::quota_identity::QuotaSnapshot,
) -> Result<Vec<crate::schedules::Schedule>, sqlx::Error> {
    if scopes.is_empty() {
        return Ok(Vec::new());
    }
    let manual_scopes: Vec<(Uuid, String)> = sqlx::query_as(
        "select machine_id, harness from quota_binding_overrides
          where owner_id=$1 and target_kind='pair' and target_subscription=$2
            and target_account=$3",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_all(&mut *conn)
    .await?;
    let machine_ids: std::collections::BTreeSet<Uuid> = scopes
        .iter()
        .map(|scope| scope.machine_id)
        .chain(manual_scopes.iter().map(|scope| scope.0))
        .collect();
    let (policy, _) = crate::session_tools::routing::load_policy(&mut *conn, owner_id).await?;
    let schedule_ids: Vec<Uuid> =
        sqlx::query_scalar("select id from schedules where owner_id=$1 order by created_at, id")
            .bind(owner_id)
            .fetch_all(&mut *conn)
            .await?;
    let mut affected = Vec::new();
    for schedule_id in schedule_ids {
        let Some(schedule) = crate::schedules::get(&mut *conn, owner_id, schedule_id).await? else {
            continue;
        };
        let intent = crate::schedules::go_intent_in_tx(&mut *conn, owner_id, schedule.id).await?;
        if !matches!(intent, Some(crate::schedules::ScheduleGoIntent::Absent)) {
            continue;
        }
        let hit = match &schedule.target {
            crate::schedules::ScheduleTarget::ExistingSession { conversation_id }
            | crate::schedules::ScheduleTarget::SessionReport { conversation_id } => {
                affected_chats.contains(conversation_id)
            }
            crate::schedules::ScheduleTarget::NewSession {
                machine_id,
                executor,
                route,
                ..
            } => {
                if !machine_ids.contains(machine_id) {
                    false
                } else if let Some(executor) = executor {
                    let delivery = crate::limits_exemption::resolve_command_from_snapshot(
                        snapshot,
                        owner_id,
                        *machine_id,
                        &executor.harness,
                        &executor.model,
                        false,
                    );
                    delivery.pair() == Some(pair)
                } else if let Some(route) = route {
                    policy.task_types.get(&route.task_type).is_some_and(|task| {
                        task.candidates.iter().any(|candidate| {
                            let delivery = crate::limits_exemption::resolve_command_from_snapshot(
                                snapshot,
                                owner_id,
                                *machine_id,
                                &candidate.harness,
                                &candidate.model,
                                false,
                            );
                            delivery.pair() == Some(pair)
                        })
                    })
                } else {
                    false
                }
            }
        };
        if hit {
            affected.push(schedule);
        }
    }
    Ok(affected)
}

pub(crate) async fn legacy_go_affected_schedules_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    scopes: &[LegacyFreeScope],
    affected_chats: &[Uuid],
) -> Result<Vec<crate::schedules::Schedule>, sqlx::Error> {
    if scopes.is_empty() {
        return Ok(Vec::new());
    }
    let snapshot = crate::quota_snapshot::load_snapshot_in_tx(&mut *conn, owner_id).await?;
    legacy_go_affected_schedules_with_snapshot_in_tx(
        conn,
        owner_id,
        pair,
        scopes,
        affected_chats,
        &snapshot,
    )
    .await
}

pub(crate) async fn legacy_go_idle_blocker_in_tx(
    conn: &mut PgConnection,
    _owner_id: Uuid,
    chats: &[Uuid],
    schedules: &[crate::schedules::Schedule],
    poll_in_flight: bool,
) -> Result<Option<&'static str>, sqlx::Error> {
    if poll_in_flight {
        return Ok(Some("poll_in_flight"));
    }
    if !chats.is_empty() {
        // owner_lost с незакрытым журналом можно вернуть в running; закрытый
        // журнал — терминальная история и конверсию не держит.
        let live: bool = sqlx::query_scalar(
            "select exists(
               select 1 from executions e
                where e.conversation_id = any($1::uuid[])
                  and (e.state in ('created','starting','running','stopping')
                       or (e.state = 'owner_lost'
                           and not exists(select 1 from journal_cursors j
                                          where j.execution_id = e.id and j.closed))))",
        )
        .bind(chats)
        .fetch_one(&mut *conn)
        .await?;
        if live {
            return Ok(Some("turn_in_flight"));
        }
        let commands: bool = sqlx::query_scalar(
            "select exists(
               select 1 from commands c
                where c.conversation_id = any($1::uuid[])
                  and (c.delivery_state <> 'completed'
                       or c.last_status in ('transmission_started','acceptance_undetermined')))",
        )
        .bind(chats)
        .fetch_one(&mut *conn)
        .await?;
        if commands {
            return Ok(Some("command_in_flight"));
        }
        let inputs: bool = sqlx::query_scalar(
            "select exists(
               select 1 from inputs i
                where i.conversation_id = any($1::uuid[])
                  and i.state in ('queued','dispatched','on_machine','transmitting',
                                  'acceptance_unconfirmed'))",
        )
        .bind(chats)
        .fetch_one(&mut *conn)
        .await?;
        if inputs {
            return Ok(Some("input_in_flight"));
        }
    }
    let ids: Vec<Uuid> = schedules.iter().map(|schedule| schedule.id).collect();
    if !ids.is_empty() {
        // `started` — и успешный итог; активным его делают незавершённый ввод,
        // работа сессии или собираемый отчёт, как в политике пересечения.
        let active_runs: bool = sqlx::query_scalar(
            "select exists(
               select 1 from schedule_runs r
                left join inputs i on i.id = r.input_id
                left join conversation_derived d on d.conversation_id = r.session_id
                where r.schedule_id = any($1::uuid[])
                  and (r.state in ('claimed','prechecking')
                       or (r.state = 'started'
                           and case when r.detail ? 'report'
                                then exists(select 1 from routine_reports rr
                                             where rr.run_id = r.id and rr.state = 'pending')
                                else (i.state in ('queued','dispatched','on_machine',
                                                  'transmitting','acceptance_unconfirmed')
                                      or d.activity_state in ('working','waiting_for_user',
                                                               'stalled'))
                                end)))",
        )
        .bind(&ids)
        .fetch_one(&mut *conn)
        .await?;
        if active_runs {
            return Ok(Some("schedule_in_flight"));
        }
    }
    Ok(None)
}

async fn assert_legacy_go_idle_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    chats: &[Uuid],
    schedules: &[crate::schedules::Schedule],
    state: &go_usage::PollState,
) -> Result<(), QuotaLifecycleError> {
    match legacy_go_idle_blocker_in_tx(
        &mut *conn,
        owner_id,
        chats,
        schedules,
        state.outstanding.is_some(),
    )
    .await?
    {
        Some(code) => Err(QuotaLifecycleError::ConfirmationStale(code)),
        None => Ok(()),
    }
}

async fn suspend_legacy_go_schedules_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    schedules: &[crate::schedules::Schedule],
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    for schedule in schedules {
        if !schedule.enabled {
            continue;
        }
        let locked: Option<Uuid> =
            sqlx::query_scalar("select id from schedules where id=$1 and owner_id=$2 for update")
                .bind(schedule.id)
                .bind(owner_id)
                .fetch_optional(&mut *conn)
                .await?;
        if locked.is_none() {
            continue;
        }
        let changed = sqlx::query(
            "update schedules set enabled=false, revision=revision+1, updated_at=$3
              where id=$1 and owner_id=$2 and enabled",
        )
        .bind(schedule.id)
        .bind(owner_id)
        .bind(now)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if changed > 0
            && let Some(updated) = crate::schedules::get(&mut *conn, owner_id, schedule.id).await?
        {
            crate::events::append(
                &mut *conn,
                crate::events::NewEvent {
                    scope: crate::events::Scope::Schedules { owner_id },
                    kind: "schedule_changed",
                    conversation_id: None,
                    execution_id: None,
                    payload: serde_json::to_value(&updated)
                        .map_err(|error| sqlx::Error::Encode(Box::new(error)))?,
                    correlation_id,
                },
            )
            .await?;
        }
    }
    Ok(())
}

pub async fn confirm_legacy_pair_conversion_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    confirmation: &ConversionConfirmation,
    now: DateTime<Utc>,
) -> Result<ConversionOutcome, QuotaLifecycleError> {
    let limits = crate::config::LimitsConfig::default();
    confirm_legacy_pair_conversion_with_limits_in_tx(
        conn,
        owner_id,
        pair,
        confirmation,
        now,
        &limits,
    )
    .await
}

pub async fn confirm_legacy_pair_conversion_with_limits_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    confirmation: &ConversionConfirmation,
    now: DateTime<Utc>,
    limits: &crate::config::LimitsConfig,
) -> Result<ConversionOutcome, QuotaLifecycleError> {
    if owner_id.is_nil()
        || pair.subscription != GO_SUBSCRIPTION
        || pair.validate().is_err()
        || confirmation.confirmation_id.is_nil()
        || confirmation.polling_machine_id.is_nil()
        || confirmation.legacy_scopes.is_empty()
    {
        return Err(QuotaLifecycleError::Invalid(
            "invalid pair conversion request",
        ));
    }
    let polling_owner: Option<Uuid> =
        sqlx::query_scalar("select owner_id from machines where id=$1")
            .bind(confirmation.polling_machine_id)
            .fetch_optional(&mut *conn)
            .await?;
    if polling_owner != Some(owner_id) {
        return Err(QuotaLifecycleError::Invalid("polling machine is not owned"));
    }
    let mut scopes = confirmation.legacy_scopes.clone();
    scopes.sort_by(|left, right| {
        (left.machine_id, left.harness.as_str()).cmp(&(right.machine_id, right.harness.as_str()))
    });
    scopes.dedup();
    for scope in &scopes {
        if scope.machine_id.is_nil() || !crate::quota_identity::valid_harness(&scope.harness) {
            return Err(QuotaLifecycleError::Invalid("invalid legacy scope"));
        }
        let owner: Option<Uuid> = sqlx::query_scalar("select owner_id from machines where id=$1")
            .bind(scope.machine_id)
            .fetch_optional(&mut *conn)
            .await?;
        if owner != Some(owner_id) {
            return Err(QuotaLifecycleError::Invalid(
                "legacy scope machine is not owned",
            ));
        }
    }
    crate::conversations::lock_owner(&mut *conn, owner_id).await?;
    go_usage::lock_poll_pair_in_tx(&mut *conn, owner_id, &pair.account).await?;
    let existing = sqlx::query_as::<_, (String, Option<Uuid>, String, Option<Uuid>)>(
        "select mode, confirmation_id, origin, polling_machine_id
           from quota_pair_lifecycle
          where owner_id=$1 and provider=$2 and account=$3 for update",
    )
    .bind(owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(&pair.account)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((mode, confirmation_id, origin, polling_machine_id)) = &existing
        && mode != "legacy"
    {
        if mode == "named"
            && *confirmation_id == Some(confirmation.confirmation_id)
            && origin == "converted"
            && *polling_machine_id == Some(confirmation.polling_machine_id)
        {
            let mapped: Vec<(Uuid, String)> = sqlx::query_as(
                "select machine_id, harness from quota_pair_legacy_scopes
                  where owner_id=$1 and provider=$2 and account=$3
                  order by machine_id, harness",
            )
            .bind(owner_id)
            .bind(GO_SUBSCRIPTION)
            .bind(&pair.account)
            .fetch_all(&mut *conn)
            .await?;
            let wanted: Vec<(Uuid, String)> = scopes
                .iter()
                .map(|scope| (scope.machine_id, scope.harness.clone()))
                .collect();
            return if mapped == wanted {
                Ok(ConversionOutcome::Replayed)
            } else {
                Err(QuotaLifecycleError::Conflict(
                    "conversion confirmation scopes differ",
                ))
            };
        }
        return Err(QuotaLifecycleError::Conflict(
            "pair already has another lifecycle",
        ));
    }

    validate_lifecycle_expectation_in_tx(
        &mut *conn,
        owner_id,
        &pair.account,
        confirmation.expected.as_ref(),
    )
    .await?;
    let declared_source = validate_declared_source_in_tx(
        &mut *conn,
        owner_id,
        &pair.account,
        confirmation.polling_machine_id,
        confirmation.expected.as_ref(),
    )
    .await?;

    // Доверенная машина опросчика отделена от старых областей исполнения:
    // переключение возможно только по строго текущему успешному снимку именно
    // этой машины и после остановки ходов, команд и журнала.
    let current = match current_go_snapshot_in_tx(
        &mut *conn,
        owner_id,
        &pair.account,
        now,
        snapshot_max_age(limits),
    )
    .await?
    {
        Ok(current) => current,
        Err(SnapshotReject::Missing | SnapshotReject::SourceMissing) => {
            return Err(QuotaLifecycleError::NoSuccessfulPoll);
        }
        Err(reason) => return Err(QuotaLifecycleError::SnapshotRejected(reason.as_str())),
    };
    if current.snapshot.machine_id != confirmation.polling_machine_id {
        return Err(QuotaLifecycleError::SnapshotRejected("polling_machine"));
    }
    if let Some((machine_id, profile_id, binding_revision, _)) = &declared_source {
        let source = current.state.source;
        if source.is_none_or(|source| {
            source.machine_id != *machine_id
                || source.profile_id != *profile_id
                || source.binding_revision != *binding_revision
        }) {
            return Err(QuotaLifecycleError::ConfirmationStale("source_mismatch"));
        }
    }
    if let Some(expected) = confirmation.expected.as_ref()
        && (expected
            .snapshot_attempt
            .is_some_and(|attempt| attempt != current.snapshot.attempt)
            || expected
                .snapshot_hub_started_at
                .is_some_and(|at| at != current.snapshot.hub_started_at))
    {
        return Err(QuotaLifecycleError::ConfirmationStale("snapshot"));
    }
    let declared = legacy_go_scopes_in_tx(&mut *conn, owner_id, &pair.account).await?;
    if sorted_scopes(&declared) != sorted_scopes(&scopes) {
        return Err(QuotaLifecycleError::Conflict("legacy_scopes_mismatch"));
    }
    let affected_chats: Vec<Uuid> =
        legacy_go_affected_chats_in_tx(&mut *conn, owner_id, pair, &scopes)
            .await?
            .into_iter()
            .map(|(id, _, _, _, _)| id)
            .collect();
    let affected_schedules =
        legacy_go_affected_schedules_in_tx(&mut *conn, owner_id, pair, &scopes, &affected_chats)
            .await?;
    assert_legacy_go_idle_in_tx(
        &mut *conn,
        owner_id,
        &affected_chats,
        &affected_schedules,
        &current.state,
    )
    .await?;

    for scope in &scopes {
        let mapped: Option<String> = sqlx::query_scalar(
            "select account from quota_pair_legacy_scopes
              where owner_id=$1 and provider=$2 and machine_id=$3 and harness=$4",
        )
        .bind(owner_id)
        .bind(GO_SUBSCRIPTION)
        .bind(scope.machine_id)
        .bind(&scope.harness)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(mapped) = mapped {
            let active_legacy = free_tier::active_in_tx(&mut *conn, scope.machine_id, now)
                .await?
                .into_iter()
                .any(|row| row.harness == scope.harness && row.provider == GO_SUBSCRIPTION);
            return Err(if active_legacy && mapped != pair.account {
                QuotaLifecycleError::AmbiguousLegacyFree
            } else {
                QuotaLifecycleError::Conflict("legacy scope already mapped")
            });
        }
    }

    if existing.is_some() {
        sqlx::query(
            "update quota_pair_lifecycle
                set mode='named', origin='converted', converted_at=$4,
                    confirmation_id=$5, polling_machine_id=$6, updated_at=$4
              where owner_id=$1 and provider=$2 and account=$3 and mode='legacy'",
        )
        .bind(owner_id)
        .bind(GO_SUBSCRIPTION)
        .bind(&pair.account)
        .bind(now)
        .bind(confirmation.confirmation_id)
        .bind(confirmation.polling_machine_id)
        .execute(&mut *conn)
        .await?;
    } else {
        sqlx::query(
            "insert into quota_pair_lifecycle
               (owner_id, provider, account, mode, origin, converted_at,
                confirmation_id, polling_machine_id, updated_at)
             values($1,$2,$3,'named','converted',$4,$5,$6,$4)",
        )
        .bind(owner_id)
        .bind(GO_SUBSCRIPTION)
        .bind(&pair.account)
        .bind(now)
        .bind(confirmation.confirmation_id)
        .bind(confirmation.polling_machine_id)
        .execute(&mut *conn)
        .await?;
    }
    let mut copied = 0;
    for scope in &scopes {
        sqlx::query(
            "insert into quota_pair_legacy_scopes
               (owner_id, provider, account, machine_id, harness, created_at)
             values($1,$2,$3,$4,$5,$6)",
        )
        .bind(owner_id)
        .bind(GO_SUBSCRIPTION)
        .bind(&pair.account)
        .bind(scope.machine_id)
        .bind(&scope.harness)
        .bind(now)
        .execute(&mut *conn)
        .await?;
        copied += free_tier::carry_over_legacy_to_account_in_tx(
            &mut *conn,
            scope.machine_id,
            &scope.harness,
            GO_SUBSCRIPTION,
            &pair.account,
            now,
        )
        .await?;
    }
    source_pair_evidence::record_confirmation_in_tx(
        &mut *conn,
        &current.snapshot,
        confirmation.confirmation_id,
        confirmation.expected.as_ref(),
    )
    .await?;
    let correlation_id = Uuid::now_v7();
    go_usage::publish_transition_snapshot_in_tx(
        &mut *conn,
        owner_id,
        &pair.account,
        &current.snapshot,
        limits,
        now,
        correlation_id,
    )
    .await?;
    suspend_legacy_go_schedules_in_tx(
        &mut *conn,
        owner_id,
        &affected_schedules,
        now,
        correlation_id,
    )
    .await?;
    Ok(ConversionOutcome::Confirmed {
        copied_free_blocks: copied,
    })
}

/// Явная регистрация новой именованной пары B, независимой от старого входа
/// (в том числе `owner`) на той же машине и харнессе. Она не занимает старую
/// область, не копирует и не размножает её бесплатный запрет и не меняет
/// поведение старого канала. Переключение уже работающей подписки на именованный
/// режим выполняет `confirm_legacy_pair_conversion_in_tx` после проверок
/// остановки/дренажа #422/#452; здесь только явное создание новой пары по
/// строго текущему первому успешному снимку доверенной машины опросчика.
pub async fn confirm_fresh_named_pair_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    confirmation: &FreshPairConfirmation,
    now: DateTime<Utc>,
) -> Result<ConversionOutcome, QuotaLifecycleError> {
    let limits = crate::config::LimitsConfig::default();
    confirm_fresh_named_pair_with_limits_in_tx(conn, owner_id, pair, confirmation, now, &limits)
        .await
}

pub async fn confirm_fresh_named_pair_with_limits_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    confirmation: &FreshPairConfirmation,
    now: DateTime<Utc>,
    limits: &crate::config::LimitsConfig,
) -> Result<ConversionOutcome, QuotaLifecycleError> {
    if owner_id.is_nil()
        || pair.subscription != GO_SUBSCRIPTION
        || pair.validate().is_err()
        || confirmation.confirmation_id.is_nil()
        || confirmation.polling_machine_id.is_nil()
    {
        return Err(QuotaLifecycleError::Invalid("invalid fresh pair request"));
    }
    let polling_owner: Option<Uuid> =
        sqlx::query_scalar("select owner_id from machines where id=$1")
            .bind(confirmation.polling_machine_id)
            .fetch_optional(&mut *conn)
            .await?;
    if polling_owner != Some(owner_id) {
        return Err(QuotaLifecycleError::Invalid("polling machine is not owned"));
    }
    crate::conversations::lock_owner(&mut *conn, owner_id).await?;
    go_usage::lock_poll_pair_in_tx(&mut *conn, owner_id, &pair.account).await?;
    let existing = sqlx::query_as::<_, (String, Option<Uuid>, String, Option<Uuid>)>(
        "select mode, confirmation_id, origin, polling_machine_id
           from quota_pair_lifecycle
          where owner_id=$1 and provider=$2 and account=$3 for update",
    )
    .bind(owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(&pair.account)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((mode, confirmation_id, origin, polling_machine_id)) = &existing {
        if mode == "named"
            && *confirmation_id == Some(confirmation.confirmation_id)
            && origin == "fresh"
            && *polling_machine_id == Some(confirmation.polling_machine_id)
        {
            let scopes: i64 = sqlx::query_scalar(
                "select count(*) from quota_pair_legacy_scopes
                  where owner_id=$1 and provider=$2 and account=$3",
            )
            .bind(owner_id)
            .bind(GO_SUBSCRIPTION)
            .bind(&pair.account)
            .fetch_one(&mut *conn)
            .await?;
            return if scopes == 0 {
                Ok(ConversionOutcome::Replayed)
            } else {
                Err(QuotaLifecycleError::Conflict(
                    "fresh pair unexpectedly owns legacy scopes",
                ))
            };
        }
        return Err(QuotaLifecycleError::Conflict(
            "pair already has another lifecycle",
        ));
    }
    // Именованная запись `owner` — только явный перевод прежнего входа, не
    // параллельная регистрация той же квоты. Также не занимаем метку, которая
    // уже принадлежит старому каналу на машине владельца без явного перевода.
    if pair.account == canterlot_proto::limits::OWNER_ACCOUNT {
        return Err(QuotaLifecycleError::Conflict(
            "owner account requires explicit legacy conversion",
        ));
    }
    let legacy_scopes = legacy_go_scopes_in_tx(&mut *conn, owner_id, &pair.account).await?;
    if !legacy_scopes.is_empty() {
        return Err(QuotaLifecycleError::Conflict(
            "account is already used by the legacy path",
        ));
    }
    validate_lifecycle_expectation_in_tx(
        &mut *conn,
        owner_id,
        &pair.account,
        confirmation.expected.as_ref(),
    )
    .await?;
    let declared_source = validate_declared_source_in_tx(
        &mut *conn,
        owner_id,
        &pair.account,
        confirmation.polling_machine_id,
        confirmation.expected.as_ref(),
    )
    .await?;
    let current = match current_go_snapshot_in_tx(
        &mut *conn,
        owner_id,
        &pair.account,
        now,
        snapshot_max_age(limits),
    )
    .await?
    {
        Ok(current) => current,
        Err(SnapshotReject::Missing | SnapshotReject::SourceMissing) => {
            return Err(QuotaLifecycleError::NoSuccessfulPoll);
        }
        Err(reason) => return Err(QuotaLifecycleError::SnapshotRejected(reason.as_str())),
    };
    if current.snapshot.machine_id != confirmation.polling_machine_id {
        return Err(QuotaLifecycleError::SnapshotRejected("polling_machine"));
    }
    if current.state.outstanding.is_some() {
        return Err(QuotaLifecycleError::ConfirmationStale("poll_in_flight"));
    }
    if let Some((machine_id, profile_id, binding_revision, _)) = &declared_source {
        let source = current.state.source;
        if source.is_none_or(|source| {
            source.machine_id != *machine_id
                || source.profile_id != *profile_id
                || source.binding_revision != *binding_revision
        }) {
            return Err(QuotaLifecycleError::ConfirmationStale("source_mismatch"));
        }
    }
    if let Some(expected) = confirmation.expected.as_ref()
        && (expected
            .snapshot_attempt
            .is_some_and(|attempt| attempt != current.snapshot.attempt)
            || expected
                .snapshot_hub_started_at
                .is_some_and(|at| at != current.snapshot.hub_started_at))
    {
        return Err(QuotaLifecycleError::ConfirmationStale("snapshot"));
    }
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, origin, converted_at,
            confirmation_id, polling_machine_id, updated_at)
         values($1,$2,$3,'named','fresh',$4,$5,$6,$4)",
    )
    .bind(owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(&pair.account)
    .bind(now)
    .bind(confirmation.confirmation_id)
    .bind(confirmation.polling_machine_id)
    .execute(&mut *conn)
    .await?;
    source_pair_evidence::record_confirmation_in_tx(
        &mut *conn,
        &current.snapshot,
        confirmation.confirmation_id,
        confirmation.expected.as_ref(),
    )
    .await?;
    let correlation_id = Uuid::now_v7();
    go_usage::publish_transition_snapshot_in_tx(
        &mut *conn,
        owner_id,
        &pair.account,
        &current.snapshot,
        limits,
        now,
        correlation_id,
    )
    .await?;
    Ok(ConversionOutcome::Confirmed {
        copied_free_blocks: 0,
    })
}

/// Только после повторной проверки истории и согласия под замками
/// владельца, машины, старого опроса, поколения и пары.
pub(crate) async fn recover_unused_pair_in_tx(
    conn: &mut PgConnection,
    sample: &go_usage::PublishedSnapshot,
    expected: &PairConfirmationExpectation,
    confirmation: Uuid,
    now: DateTime<Utc>,
    limits: &crate::config::LimitsConfig,
) -> Result<(), QuotaLifecycleError> {
    let owner = sample.owner_id;
    let account = &sample.pair.account;
    let changed = sqlx::query(
        "update quota_pair_lifecycle set mode='named', converted_at=$3, updated_at=$3,
            confirmation_id=$4, polling_machine_id=$5
         where owner_id=$1 and provider='opencode' and account=$2 and mode='legacy'
           and origin='fresh' and polling_machine_id is null and updated_at=$6",
    )
    .bind(owner)
    .bind(account)
    .bind(now)
    .bind(confirmation)
    .bind(sample.machine_id)
    .bind(expected.lifecycle_updated_at)
    .execute(&mut *conn)
    .await?;
    if changed.rows_affected() != 1 {
        return Err(QuotaLifecycleError::ConfirmationStale("lifecycle"));
    }
    source_pair_evidence::record_confirmation_in_tx(conn, sample, confirmation, Some(expected))
        .await?;
    // При обычной регистрации свидетельство может отсутствовать. Здесь
    // нулевой результат INSERT SELECT требует отката всей транзакции.
    let pinned = sqlx::query(
        "update go_confirmed_source_pins p set recovery_rollback_at=$4, recovery_trial_id=t.id
           from go_current_managed_named_sources s join go_usage_snapshots t
             on t.owner_id=s.owner_id and t.account=s.account and t.attempt=$5 and t.poll_kind='trial'
          where s.owner_id=$1 and s.account=$2 and s.confirmation_id=$3
            and (p.owner_id,p.account,p.restore_generation,p.machine_id,p.profile_id,p.binding_revision,
                 p.account_revision,p.declaration_lineage,p.activation_epoch,p.confirmation_id)
              = (s.owner_id,s.account,s.restore_generation,s.machine_id,s.profile_id,s.binding_revision,
                 s.account_revision,s.declaration_lineage,s.activation_epoch,s.confirmation_id)
            and p.recovery_trial_id is null"
    )
    .bind(owner)
    .bind(account)
    .bind(confirmation)
    .bind(expected.lifecycle_updated_at)
    .bind(sample.attempt as i64)
    .execute(&mut *conn)
    .await?;
    if pinned.rows_affected() != 1 {
        return Err(QuotaLifecycleError::ConfirmationStale("recovery_evidence"));
    }
    if !crate::go_native_approval::retire_recovered_generation(
        conn,
        owner,
        sample.machine_id,
        account,
    )
    .await
    .map_err(|crate::go_native_approval::ApprovalError::Db(error)| error)?
    {
        return Err(QuotaLifecycleError::ConfirmationStale("recovery_catalog"));
    }
    crate::go_policy::retire_replaced_profile_permissions_in_tx(conn, owner, account, now).await?;
    go_usage::publish_transition_snapshot_in_tx(
        conn,
        owner,
        account,
        sample,
        limits,
        now,
        Uuid::now_v7(),
    )
    .await?;
    Ok(())
}

/// Факты бесплатного запрета именованной пары. Учётная запись читается только
/// в своей области; активный legacy-запрет без однозначного закрепления за этой
/// же парой закрывает путь до выяснения или истечения, но не размножается на
/// учётные записи, чья старая область уже закреплена за другой парой.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FreeBlockFacts {
    pub blocked: bool,
    pub resets_at: Option<DateTime<Utc>>,
    pub ambiguous_legacy: bool,
}

pub async fn named_pair_free_block_facts_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    provider: &str,
    account: &str,
    now: DateTime<Utc>,
) -> Result<FreeBlockFacts, sqlx::Error> {
    pair_free_block_facts_in_tx(
        conn,
        owner_id,
        machine_id,
        harness,
        FreeBlockProviders {
            subscription: provider,
            model_provider: provider,
        },
        account,
        now,
    )
    .await
}

/// Исчерпание относится к провайдеру модели. Область legacy принадлежит подписке.
pub(crate) async fn native_pair_free_block_facts_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    model: &str,
    account: &str,
    now: DateTime<Utc>,
) -> Result<FreeBlockFacts, sqlx::Error> {
    pair_free_block_facts_in_tx(
        conn,
        owner_id,
        machine_id,
        harness,
        FreeBlockProviders {
            subscription: GO_SUBSCRIPTION,
            model_provider: free_tier::provider_of(model),
        },
        account,
        now,
    )
    .await
}

struct FreeBlockProviders<'a> {
    subscription: &'a str,
    model_provider: &'a str,
}

async fn pair_free_block_facts_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    providers: FreeBlockProviders<'_>,
    account: &str,
    now: DateTime<Utc>,
) -> Result<FreeBlockFacts, sqlx::Error> {
    let applies = |row: &free_tier::FreeTierExhaustion| {
        row.harness == harness && row.provider == providers.model_provider
    };
    if owner_id.is_nil() || !valid_account(account) {
        return Err(sqlx::Error::InvalidArgument(
            "invalid free block query".into(),
        ));
    }
    let mut facts = FreeBlockFacts {
        blocked: false,
        resets_at: None,
        ambiguous_legacy: false,
    };
    let scoped = free_tier::active_scoped_in_tx(&mut *conn, machine_id, account, now).await?;
    for row in scoped.into_iter().filter(applies) {
        facts.blocked = true;
        facts.resets_at = Some(
            facts
                .resets_at
                .map_or(row.resets_at, |known| known.max(row.resets_at)),
        );
    }
    if providers.subscription != GO_SUBSCRIPTION {
        return Ok(facts);
    }
    let origin: Option<String> = sqlx::query_scalar(
        "select origin from quota_pair_lifecycle
          where owner_id=$1 and provider=$2 and account=$3",
    )
    .bind(owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    if origin.as_deref() == Some("fresh") {
        return Ok(facts);
    }
    let legacy: Vec<free_tier::FreeTierExhaustion> =
        free_tier::active_scoped_in_tx(&mut *conn, machine_id, free_tier::LEGACY_ACCOUNT, now)
            .await?
            .into_iter()
            .filter(applies)
            .collect();
    if legacy.is_empty() {
        return Ok(facts);
    }
    let mapped: Option<String> = sqlx::query_scalar(
        "select account from quota_pair_legacy_scopes
          where owner_id=$1 and provider=$2 and machine_id=$3 and harness=$4",
    )
    .bind(owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(machine_id)
    .bind(harness)
    .fetch_optional(&mut *conn)
    .await?;
    match mapped.as_deref() {
        Some(other) if other != account => {}
        Some(_) => {
            for row in legacy {
                facts.blocked = true;
                facts.resets_at = Some(
                    facts
                        .resets_at
                        .map_or(row.resets_at, |known| known.max(row.resets_at)),
                );
            }
        }
        None => {
            facts.ambiguous_legacy = true;
            for row in legacy {
                facts.blocked = true;
                facts.resets_at = Some(
                    facts
                        .resets_at
                        .map_or(row.resets_at, |known| known.max(row.resets_at)),
                );
            }
        }
    }
    Ok(facts)
}

/// Учётная область бесплатного запрета для факта `LimitReached`: именованная
/// пара пишет в свою запись, непереведённая — в прежнюю legacy-область.
pub async fn free_tier_scope_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
) -> Result<String, sqlx::Error> {
    if is_named_pair_in_tx(&mut *conn, owner_id, provider, account).await? {
        Ok(account.to_owned())
    } else {
        Ok(free_tier::LEGACY_ACCOUNT.to_owned())
    }
}

/// Отметить реальный отказ окна у активного эпизода: позже прямой опрос обязан
/// быть инициирован не раньше этой границы.
pub async fn record_episode_refusal_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    window: Window,
    at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update quota_episodes
            set last_refusal_at=greatest(
                coalesce(last_refusal_at, opened_at), $5)
          where owner_id=$1 and subscription=$2 and account=$3
            and kind='quota' and window_kind=$4 and state='active'",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .bind(window.as_str())
    .bind(at)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Граница попыток фиксируется под замком пары независимо от текущего
/// эпизода окна. Ошибка без срока может прийти до или после обычного отказа.
pub(crate) async fn record_manual_pi_refusal_in_tx(
    conn: &mut PgConnection,
    episode_id: Uuid,
    command_id: Uuid,
    new_episode: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into go_pi_manual_refusals
           (owner_id, account, window_kind, activation_epoch, confirmation_id,
            restore_generation, machine_id, profile_id, refused_at, attempt_floor, manual_episode_id)
         select e.owner_id, e.account, e.window_kind, l.activation_epoch, l.confirmation_id,
                i.restore_generation, b.machine_id, b.profile_id, e.last_refusal_at, p.latest_attempt,
                case when $3 then e.id end
           from quota_episodes e
           join quota_pair_lifecycle l on l.owner_id=e.owner_id
                and l.provider=e.subscription and l.account=e.account
           join go_usage_poll_state p on p.owner_id=e.owner_id
                and p.provider=e.subscription and p.account=e.account
           join installation i on i.owner_id=e.owner_id
           join quota_turn_assignments t on t.turn_id=$2 and t.owner_id=e.owner_id
                and t.subscription=e.subscription and t.account=e.account
           join go_command_bindings b on b.command_id=t.turn_id and b.account=t.account
          where e.id=$1 and e.subscription='opencode' and e.kind='quota' and e.state='active'
            and t.harness='pi' and t.billing='paid' and t.registered_at >= l.activation_established_at
            and b.harness='pi' and b.kind='go_input' and b.pricing='paid'
            and l.mode='named' and l.activation_epoch is not null and l.confirmation_id is not null
         on conflict (owner_id, account, window_kind, activation_epoch, confirmation_id,
                      restore_generation, machine_id, profile_id) do update
           set refused_at=greatest(go_pi_manual_refusals.refused_at, excluded.refused_at),
               attempt_floor=greatest(go_pi_manual_refusals.attempt_floor, excluded.attempt_floor),
               manual_episode_id=coalesce(excluded.manual_episode_id, go_pi_manual_refusals.manual_episode_id)",
    )
    .bind(episode_id)
    .bind(command_id)
    .bind(new_episode)
    .execute(conn)
    .await?;
    Ok(())
}

/// Обычный отказ, попавший в тот же эпизод, больше нельзя снять по правилу Pi.
/// Граница независимого отказа Pi продолжает действовать.
pub(crate) async fn detach_manual_pi_episode_in_tx(
    conn: &mut PgConnection,
    episode_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update go_pi_manual_refusals set manual_episode_id=null where manual_episode_id=$1",
    )
    .bind(episode_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Под замком пары новый авторитетный замер подтверждает только отказы своего
/// профиля и поколения активации. Паузы разговоров и эпизоды со сроком здесь
/// не меняются. Текущую ревизию проверяет происхождение снимка, а не старый ввод.
pub(crate) async fn resolve_manual_pi_refusals_in_tx(
    conn: &mut PgConnection,
    snapshot: &go_usage::PublishedSnapshot,
    now: DateTime<Utc>,
    max_age: StdDuration,
) -> Result<(), sqlx::Error> {
    let owner_id = snapshot.owner_id;
    let account = &snapshot.pair.account;
    let attempt = i64::try_from(snapshot.attempt)
        .map_err(|_| sqlx::Error::Protocol("invalid snapshot attempt".into()))?;
    let matching: Vec<Uuid> = sqlx::query_scalar(
        "select m.id from go_pi_manual_refusals m
           join quota_pair_lifecycle l on l.owner_id=m.owner_id and l.provider='opencode'
                and l.account=m.account and l.activation_epoch=m.activation_epoch
                and l.confirmation_id=m.confirmation_id
          where m.owner_id=$1 and m.account=$2 and m.machine_id=$3 and m.profile_id=$4
            and m.restore_generation=$5 and m.attempt_floor < $6 and m.refused_at < $7",
    )
    .bind(owner_id)
    .bind(account)
    .bind(snapshot.machine_id)
    .bind(snapshot.profile_id)
    .bind(snapshot.restore_generation)
    .bind(attempt)
    .bind(snapshot.hub_started_at)
    .fetch_all(&mut *conn)
    .await?;
    if matching.is_empty() {
        return Ok(());
    }
    let Ok(current) =
        current_go_snapshot_in_tx(&mut *conn, owner_id, account, now, max_age).await?
    else {
        return Ok(());
    };
    if current.snapshot.attempt != snapshot.attempt
        || !go_usage::has_current_named_provenance_in_tx(
            &mut *conn,
            owner_id,
            account,
            snapshot.attempt,
        )
        .await?
    {
        return Ok(());
    }
    sqlx::query(
        "with recovered as (
           delete from go_pi_manual_refusals where id=any($1) returning manual_episode_id
         )
         update quota_episodes set state='closed', closed_at=$2
          where id in (select manual_episode_id from recovered)
            and state='active' and kind='quota' and resets_at is null",
    )
    .bind(&matching)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

pub(crate) async fn record_manual_pi_pause_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    account: &str,
    window: Window,
    model: &str,
) -> Result<bool, sqlx::Error> {
    let inserted = sqlx::query(
        "insert into go_pi_manual_pauses(conversation_id, account, window_kind, model)
         values($1,$2,$3,$4) on conflict do nothing",
    )
    .bind(conversation_id)
    .bind(account)
    .bind(window.as_str())
    .bind(model)
    .execute(conn)
    .await?;
    Ok(inserted.rows_affected() != 0)
}

pub(crate) async fn clear_manual_pi_pauses_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("delete from go_pi_manual_pauses where conversation_id=$1")
        .bind(conversation_id)
        .execute(conn)
        .await?;
    Ok(())
}

fn manual_pi_pause_key(pause: &crate::model::PauseReason) -> Option<(&str, &str, &str)> {
    match pause {
        crate::model::PauseReason::LimitReached {
            provider: Some(provider),
            account,
            window: Some(window),
            resets_at: None,
            unmetered: false,
            model: Some(model),
        } if provider == GO_SUBSCRIPTION => Some((account, window, model)),
        // Локальный отказ старого Pi не записывает модель или метку подписки.
        crate::model::PauseReason::LimitReached {
            provider: Some(provider),
            account,
            window: Some(window),
            resets_at: None,
            unmetered: false,
            model: None,
        } if provider == "pi" => Some((account, window, "")),
        _ => None,
    }
}

pub(crate) async fn manual_pi_pause_keys_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    pauses: &[crate::model::PauseReason],
) -> Result<Vec<(String, String, String)>, sqlx::Error> {
    if !pauses
        .iter()
        .any(|pause| manual_pi_pause_key(pause).is_some())
    {
        return Ok(Vec::new());
    }
    sqlx::query_as(
        "select account, window_kind, model from go_pi_manual_pauses where conversation_id=$1",
    )
    .bind(conversation_id)
    .fetch_all(conn)
    .await
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ManualPiPauseScope {
    Conversation,
    Reason,
}

#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct ManualPiPauseView {
    /// Индекс с нуля в массиве pause_reasons этого снимка или события.
    #[schema(minimum = 0)]
    pub index: usize,
    pub scope: ManualPiPauseScope,
}

fn manual_pi_pause_scope(
    pause: &crate::model::PauseReason,
    keys: &[(String, String, String)],
) -> Option<ManualPiPauseScope> {
    let (account, window, model) = manual_pi_pause_key(pause)?;
    keys.iter()
        .any(|(tag_account, tag_window, tag_model)| {
            tag_account == account && tag_window == window && tag_model == model
        })
        .then_some(if model.is_empty() {
            ManualPiPauseScope::Conversation
        } else {
            ManualPiPauseScope::Reason
        })
}

pub(crate) fn is_manual_pi_pause(
    pause: &crate::model::PauseReason,
    keys: &[(String, String, String)],
) -> bool {
    manual_pi_pause_scope(pause, keys).is_some()
}

pub(crate) fn has_legacy_manual_pi_pause(
    pauses: &[crate::model::PauseReason],
    keys: &[(String, String, String)],
) -> bool {
    pauses
        .iter()
        .any(|pause| manual_pi_pause_scope(pause, keys) == Some(ManualPiPauseScope::Conversation))
}

pub(crate) async fn manual_pi_pause_views_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    pauses: &[crate::model::PauseReason],
) -> Result<Vec<ManualPiPauseView>, sqlx::Error> {
    let keys = manual_pi_pause_keys_in_tx(conn, conversation_id, pauses).await?;
    Ok(pauses
        .iter()
        .enumerate()
        .filter_map(|(index, pause)| {
            manual_pi_pause_scope(pause, &keys).map(|scope| ManualPiPauseView { index, scope })
        })
        .collect())
}

/// Проверка сброса удержания именованной пары Go. Реального отказа мало: нужен
/// прямой опрос, начатый хабом после отказа и не раньше старого срока сброса,
/// с тремя окнами `ok` ниже предела, новым сроком целевого окна и без более
/// позднего отказа. Неизвестный срок или отсутствие эпизода — ручное
/// разбирательство, а не угаданное окно.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedResetCheck {
    Verified,
    NotReset,
    NoReading,
    Manual,
}

pub(crate) fn snapshot_window(
    snapshot: &go_usage::PublishedSnapshot,
    window: Window,
) -> Option<&go_usage::WindowSnapshot> {
    match window {
        Window::FiveHour => Some(&snapshot.rolling),
        Window::Weekly => Some(&snapshot.weekly),
        Window::Monthly => Some(&snapshot.monthly),
        Window::WeeklyFable => None,
    }
}

pub(crate) fn window_ok(window: &go_usage::WindowSnapshot) -> bool {
    window.status == WindowStatus::Ok && window.percent < 100
}

pub(crate) fn snapshot_proves_episode_reset(
    snapshot: &go_usage::PublishedSnapshot,
    state: &go_usage::PollState,
    window: Window,
    old_reset: DateTime<Utc>,
    refusal_at: DateTime<Utc>,
) -> bool {
    let Some(source) = state.source else {
        return false;
    };
    if snapshot.machine_id != source.machine_id
        || snapshot.profile_id != source.profile_id
        || snapshot.binding_revision != source.binding_revision
    {
        return false;
    }
    if snapshot.hub_started_at < refusal_at || snapshot.hub_started_at < old_reset {
        return false;
    }
    let Some(target) = snapshot_window(snapshot, window) else {
        return false;
    };
    if !window_ok(target) || target.resets_at <= old_reset {
        return false;
    }
    window_ok(&snapshot.rolling) && window_ok(&snapshot.weekly) && window_ok(&snapshot.monthly)
}

fn window_from_db(value: &str) -> Option<Window> {
    match value {
        "five_hour" => Some(Window::FiveHour),
        "weekly" => Some(Window::Weekly),
        "monthly" => Some(Window::Monthly),
        "weekly_fable" => Some(Window::WeeklyFable),
        _ => None,
    }
}

/// Есть ли у именованной платной пары действующий отказ/удержание, который ещё
/// не доказан успешным снимком текущего источника. Для эпизода Pi без срока
/// нужно доказанное происхождение замера после отказа. Удержания и паузы
/// очереди сохраняют запрет до их снятия.
pub(crate) async fn paid_hard_hold_active_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    if owner_id.is_nil() || pair.validate().is_err() {
        return Err(sqlx::Error::InvalidArgument(
            "invalid paid hold pair".into(),
        ));
    }
    if pair.subscription == GO_SUBSCRIPTION
        && sqlx::query_scalar::<_, bool>(
            "select exists(select 1 from go_pi_manual_refusals where owner_id=$1 and account=$2)",
        )
        .bind(owner_id)
        .bind(&pair.account)
        .fetch_one(&mut *conn)
        .await?
    {
        return Ok(true);
    }
    type EpisodeRow = (
        String,
        Option<DateTime<Utc>>,
        DateTime<Utc>,
        Option<DateTime<Utc>>,
    );
    let episodes: Vec<EpisodeRow> = sqlx::query_as(
        "select window_kind, resets_at, opened_at, last_refusal_at
           from quota_episodes
          where owner_id=$1 and subscription=$2 and account=$3
            and kind='quota' and state='active'",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_all(&mut *conn)
    .await?;
    if !episodes.is_empty() {
        let current = current_go_snapshot_in_tx(
            &mut *conn,
            owner_id,
            &pair.account,
            now,
            StdDuration::from_secs(5 * 60),
        )
        .await?;
        let Ok(current) = current else {
            return Ok(true);
        };
        for (window_kind, resets_at, opened_at, last_refusal_at) in episodes {
            let Some(window) = window_from_db(&window_kind) else {
                return Ok(true);
            };
            let Some(old_reset) = resets_at else {
                return Ok(true);
            };
            let refusal_at = last_refusal_at.unwrap_or(opened_at);
            if !snapshot_proves_episode_reset(
                &current.snapshot,
                &current.state,
                window,
                old_reset,
                refusal_at,
            ) {
                return Ok(true);
            }
        }
    }
    type QueueReasonsRow = (
        sqlx::types::Json<Vec<crate::model::HoldReason>>,
        sqlx::types::Json<Vec<crate::model::PauseReason>>,
    );
    let rows: Vec<QueueReasonsRow> = sqlx::query_as(
        "select q.hold_reasons, q.pause_reasons
           from conversations c join queue_state q on q.conversation_id=c.id
          where c.owner_id=$1 and not q.closed",
    )
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    for (holds, pauses) in rows {
        if holds.0.iter().any(|hold| match hold {
            crate::model::HoldReason::QuotaExhausted {
                provider,
                account,
                unmetered,
                ..
            } => provider == &pair.subscription && account == &pair.account && !*unmetered,
            _ => false,
        }) {
            return Ok(true);
        }
        if pauses.0.iter().any(|pause| match pause {
            crate::model::PauseReason::LimitReached {
                provider: Some(provider),
                account,
                unmetered,
                ..
            } => provider == &pair.subscription && account == &pair.account && !*unmetered,
            _ => false,
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub async fn check_named_go_reset_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    provider: &str,
    account: &str,
    window: Window,
    wake_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<NamedResetCheck, sqlx::Error> {
    if owner_id.is_nil() || provider != GO_SUBSCRIPTION || !valid_account(account) {
        return Ok(NamedResetCheck::Manual);
    }
    type RefusalEpisodeRow = (
        Uuid,
        DateTime<Utc>,
        Option<DateTime<Utc>>,
        Option<DateTime<Utc>>,
    );
    let episode: Option<RefusalEpisodeRow> = sqlx::query_as(
        "select id, opened_at, resets_at, last_refusal_at
               from quota_episodes
              where owner_id=$1 and subscription=$2 and account=$3
                and kind='quota' and window_kind=$4 and state='active'
              order by opened_at desc, id desc limit 1",
    )
    .bind(owner_id)
    .bind(provider)
    .bind(account)
    .bind(window.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let Some((_, opened_at, Some(old_reset), last_refusal_at)) = episode else {
        // Без активного эпизода или известной границы сброса нельзя доказать,
        // что низкое показание относится к новому окну после реального отказа.
        return Ok(NamedResetCheck::Manual);
    };
    let refusal_at = last_refusal_at.unwrap_or(opened_at);
    if wake_at > now {
        return Ok(NamedResetCheck::NotReset);
    }
    let current = match current_go_snapshot_in_tx(
        &mut *conn,
        owner_id,
        account,
        now,
        StdDuration::from_secs(300),
    )
    .await?
    {
        Ok(current) => current,
        Err(SnapshotReject::Missing | SnapshotReject::SourceMissing) => {
            return Ok(NamedResetCheck::NoReading);
        }
        Err(_) => return Ok(NamedResetCheck::NotReset),
    };
    if !snapshot_proves_episode_reset(
        &current.snapshot,
        &current.state,
        window,
        old_reset,
        refusal_at,
    ) {
        return Ok(NamedResetCheck::NotReset);
    }
    Ok(NamedResetCheck::Verified)
}

/// Факты запаса для Авто и явного выбора #431. Порог передаёт вызывающий;
/// резерв здесь только явный факт и автоматически не вычитается.
#[derive(Clone, Debug, PartialEq)]
pub struct HeadroomFacts {
    pub margins: [f64; 3],
    pub margin: f64,
    pub turn_cost: u8,
    pub active_paid: u64,
    pub awaiting_reflection_paid: u64,
    pub unobserved: u64,
    pub score: f64,
    pub positive: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SelectorAccountFacts {
    pub pair: QuotaPair,
    pub source_mode: PairSourceMode,
    pub eligibility: go_selection::AccountEligibility,
    pub eligibility_reason: Option<&'static str>,
    pub status: go_selection::AccountStatus,
    pub windows: go_selection::PaidWindows,
    pub last_success_snapshot: Option<go_usage::PublishedSnapshot>,
    pub free_block: FreeBlockFacts,
    pub reserve_active: bool,
    pub reserve_resets_at: Option<DateTime<Utc>>,
    pub workload: crate::quota_turns::TurnWorkload,
    pub(crate) historical_paid: u64,
    pub headroom: Option<HeadroomFacts>,
    pub snapshot_age_seconds: Option<i64>,
    pub snapshot_current: bool,
    pub auto_fresh: bool,
    pub paid_hard_hold: bool,
}

pub struct SelectorFactsRequest<'a> {
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub harness: &'a str,
    pub account: &'a str,
    pub pair: &'a QuotaPair,
    pub billing: go_selection::BillingEvidence,
    pub thresholds: go_selection::EffectiveThresholds,
    pub expected_minutes: i64,
    pub stale_after: StdDuration,
    pub turn_cost: go_selection::TurnCost,
    pub now: DateTime<Utc>,
}

pub(crate) fn forecast_verdict(
    forecast: Option<crate::limits_forecast::Forecast>,
    used_percent: f64,
    resets_at: DateTime<Utc>,
    threshold: f64,
    expected_minutes: i64,
    now: DateTime<Utc>,
) -> go_selection::ForecastVerdict {
    let Some(forecast) = forecast else {
        return go_selection::ForecastVerdict::NoForecast;
    };
    let task_end = now + Duration::minutes(expected_minutes);
    if resets_at <= task_end {
        return go_selection::ForecastVerdict::Clear;
    }
    let pace = forecast.pace_permille_per_hour() / 10.0;
    let projected = used_percent + pace * expected_minutes as f64 / 60.0;
    if projected > threshold {
        go_selection::ForecastVerdict::Blocked {
            reason: format!(
                "projected {:.1}% over threshold {:.1}%",
                projected, threshold
            ),
        }
    } else {
        go_selection::ForecastVerdict::Clear
    }
}

#[allow(clippy::too_many_arguments)]
async fn load_window_reading(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
    window: Window,
    snapshot: &go_usage::PublishedSnapshot,
    fresh: bool,
    threshold: f64,
    expected_minutes: i64,
    now: DateTime<Utc>,
) -> Result<Option<go_selection::WindowReading>, sqlx::Error> {
    let Some(window_snapshot) = snapshot_window(snapshot, window) else {
        return Ok(None);
    };
    if !threshold.is_finite() || !(0.0..=100.0).contains(&threshold) {
        return Ok(Some(go_selection::WindowReading {
            used_percent: f64::from(window_snapshot.percent),
            freshness: if fresh {
                go_selection::Freshness::Fresh
            } else {
                go_selection::Freshness::Stale
            },
            status: go_selection::WindowStatus::Unknown,
            forecast: go_selection::ForecastVerdict::NoForecast,
        }));
    }
    let forecast = crate::limits_forecast::load(
        &mut *conn,
        provider,
        account,
        window,
        crate::limits_forecast::Reading {
            used_permille: u16::from(window_snapshot.percent) * 10,
            resets_at: Some(window_snapshot.resets_at),
            observed_at: snapshot.worker_fetched_at,
        },
        now,
    )
    .await?;
    let used_percent = f64::from(window_snapshot.percent);
    let status = match window_snapshot.status {
        WindowStatus::RateLimited => go_selection::WindowStatus::RateLimited,
        WindowStatus::Ok if window_snapshot.percent >= 100 => go_selection::WindowStatus::Exhausted,
        WindowStatus::Ok => go_selection::WindowStatus::Ok,
    };
    Ok(Some(go_selection::WindowReading {
        used_percent,
        freshness: if fresh {
            go_selection::Freshness::Fresh
        } else {
            go_selection::Freshness::Stale
        },
        status,
        forecast: forecast_verdict(
            forecast,
            used_percent,
            window_snapshot.resets_at,
            threshold,
            expected_minutes,
            now,
        ),
    }))
}

#[allow(clippy::too_many_arguments)]
async fn load_windows_for_snapshot(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
    snapshot: &go_usage::PublishedSnapshot,
    fresh: bool,
    thresholds: go_selection::EffectiveThresholds,
    expected_minutes: i64,
    now: DateTime<Utc>,
) -> Result<go_selection::PaidWindows, sqlx::Error> {
    Ok(go_selection::PaidWindows {
        five_hour: load_window_reading(
            &mut *conn,
            provider,
            account,
            Window::FiveHour,
            snapshot,
            fresh,
            thresholds.five_hour,
            expected_minutes,
            now,
        )
        .await?,
        weekly: load_window_reading(
            &mut *conn,
            provider,
            account,
            Window::Weekly,
            snapshot,
            fresh,
            thresholds.weekly,
            expected_minutes,
            now,
        )
        .await?,
        monthly: load_window_reading(
            &mut *conn,
            provider,
            account,
            Window::Monthly,
            snapshot,
            fresh,
            thresholds.monthly,
            expected_minutes,
            now,
        )
        .await?,
    })
}

/// Явные факты пары для будущего селектора #431: допуск, свежесть и три окна
/// авторитетного прямого снимка, резерв, бесплатный запрет, уникальные ходы и
/// запас/счёт. Старый канал не выдаётся за именованный снимок.
pub async fn load_selector_account_facts_in_tx(
    conn: &mut PgConnection,
    request: &SelectorFactsRequest<'_>,
) -> Result<SelectorAccountFacts, QuotaLifecycleError> {
    load_named_selector_facts_in_tx(conn, request, false).await
}

pub(crate) async fn load_named_selector_facts_in_tx(
    conn: &mut PgConnection,
    request: &SelectorFactsRequest<'_>,
    include_paid_history: bool,
) -> Result<SelectorAccountFacts, QuotaLifecycleError> {
    if request.owner_id.is_nil()
        || request.machine_id.is_nil()
        || !crate::quota_identity::valid_harness(request.harness)
        || request.pair.subscription != GO_SUBSCRIPTION
        || request.pair.account != request.account
        || request.pair.validate().is_err()
    {
        return Err(QuotaLifecycleError::Invalid(
            "invalid selector facts request",
        ));
    }
    // Один связный снимок пары: ответ публикации и чтение допуска
    // сериализуются замком пары, иначе state и snapshot могут разойтись.
    go_usage::lock_poll_pair_in_tx(&mut *conn, request.owner_id, &request.pair.account).await?;
    let mode = pair_source_mode_in_tx(
        &mut *conn,
        request.owner_id,
        &request.pair.subscription,
        &request.pair.account,
    )
    .await?;
    let state =
        go_usage::load_poll_state_in_tx(&mut *conn, request.owner_id, &request.pair.account)
            .await?;
    let snapshot =
        go_usage::load_latest_snapshot_in_tx(&mut *conn, request.owner_id, &request.pair.account)
            .await?;
    let free_block = named_pair_free_block_facts_in_tx(
        &mut *conn,
        request.owner_id,
        request.machine_id,
        request.harness,
        GO_SUBSCRIPTION,
        request.account,
        request.now,
    )
    .await?;
    let reserve: Option<(bool, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select weekly_reserve_active, weekly_reserve_resets_at
           from provider_limits where provider=$1 and account=$2",
    )
    .bind(&request.pair.subscription)
    .bind(&request.pair.account)
    .fetch_optional(&mut *conn)
    .await?;
    let (reserve_active, reserve_resets_at) = reserve.unwrap_or((false, None));
    let (workload, historical_paid) = if include_paid_history
        && mode == PairSourceMode::Named
        && request.billing == go_selection::BillingEvidence::Paid
    {
        let snapshot = crate::quota_turns::history::historical_workload_in_tx(
            &mut *conn,
            request.owner_id,
            request.pair,
        )
        .await?;
        let historical_paid = snapshot.additional.iter().fold(0_u64, |total, source| {
            total
                .saturating_add(source.live_paid)
                .saturating_add(source.unreflected_paid)
                .saturating_add(source.purged_paid)
        });
        (snapshot.base, historical_paid)
    } else {
        (
            crate::quota_turns::turn_workload_in_tx(&mut *conn, request.owner_id, request.pair)
                .await?,
            0,
        )
    };

    let strict_limit = request.stale_after.min(StdDuration::from_secs(5 * 60));
    let strict = current_go_snapshot_in_tx(
        &mut *conn,
        request.owner_id,
        &request.pair.account,
        request.now,
        strict_limit,
    )
    .await?;
    let snapshot_current = strict.is_ok();
    let auto_fresh = strict.is_ok();
    let paid_hard_hold =
        paid_hard_hold_active_in_tx(&mut *conn, request.owner_id, request.pair, request.now)
            .await?;
    let source_missing = state.as_ref().and_then(|state| state.source).is_none();
    let (eligibility, eligibility_reason) = if mode != PairSourceMode::Named {
        (
            go_selection::AccountEligibility::Unavailable,
            Some("legacy_pair"),
        )
    } else if request.billing == go_selection::BillingEvidence::Free {
        (go_selection::AccountEligibility::Eligible, None)
    } else if paid_hard_hold {
        (
            go_selection::AccountEligibility::Unavailable,
            Some("paid_hard_hold"),
        )
    } else {
        match &strict {
            Ok(_) => (go_selection::AccountEligibility::Eligible, None),
            Err(SnapshotReject::SourceMissing | SnapshotReject::Missing) => (
                go_selection::AccountEligibility::Unavailable,
                Some(if source_missing {
                    "source_missing"
                } else {
                    "snapshot_missing"
                }),
            ),
            Err(SnapshotReject::SourceMismatch | SnapshotReject::NotLatestSuccess) => (
                go_selection::AccountEligibility::Unavailable,
                Some("snapshot_source_mismatch"),
            ),
            Err(_) => (go_selection::AccountEligibility::Eligible, None),
        }
    };
    let status = if state
        .as_ref()
        .is_some_and(|state| state.last_failure.is_some())
    {
        go_selection::AccountStatus::Error
    } else if snapshot.is_none() || source_missing {
        go_selection::AccountStatus::Unknown
    } else {
        go_selection::AccountStatus::Ready
    };
    let snapshot_age_seconds = snapshot.as_ref().map(|snapshot| {
        request
            .now
            .signed_duration_since(snapshot.hub_started_at)
            .num_seconds()
    });
    let windows = match (&strict, snapshot.as_ref()) {
        (Ok(current), _) => {
            load_windows_for_snapshot(
                &mut *conn,
                &request.pair.subscription,
                &request.pair.account,
                &current.snapshot,
                true,
                request.thresholds,
                request.expected_minutes,
                request.now,
            )
            .await?
        }
        (Err(SnapshotReject::WindowNotOk), Some(raw)) => {
            load_windows_for_snapshot(
                &mut *conn,
                &request.pair.subscription,
                &request.pair.account,
                raw,
                false,
                request.thresholds,
                request.expected_minutes,
                request.now,
            )
            .await?
        }
        _ => go_selection::PaidWindows {
            five_hour: None,
            weekly: None,
            monthly: None,
        },
    };
    let headroom = if strict.is_ok() {
        headroom_with_history(
            request.thresholds,
            &windows,
            workload,
            request.turn_cost,
            historical_paid,
        )
    } else {
        None
    };
    Ok(SelectorAccountFacts {
        pair: request.pair.clone(),
        source_mode: mode,
        eligibility,
        eligibility_reason,
        status,
        windows,
        last_success_snapshot: snapshot,
        free_block,
        reserve_active,
        reserve_resets_at,
        workload,
        historical_paid,
        headroom,
        snapshot_age_seconds,
        snapshot_current,
        auto_fresh,
        paid_hard_hold,
    })
}

/// Явный расчёт запаса Авто: минимум эффективного порога минус расход по трём
/// окнам, затем вычет K за каждый активный/ожидающий ход и будущий запуск.
/// Явный выбор эти факты не добавляет к своим проверкам.
pub fn headroom_facts(
    thresholds: go_selection::EffectiveThresholds,
    windows: &go_selection::PaidWindows,
    workload: crate::quota_turns::TurnWorkload,
    turn_cost: go_selection::TurnCost,
) -> Option<HeadroomFacts> {
    headroom_with_history(thresholds, windows, workload, turn_cost, 0)
}

fn headroom_with_history(
    thresholds: go_selection::EffectiveThresholds,
    windows: &go_selection::PaidWindows,
    workload: crate::quota_turns::TurnWorkload,
    turn_cost: go_selection::TurnCost,
    historical_paid: u64,
) -> Option<HeadroomFacts> {
    let values = [
        (thresholds.five_hour, windows.five_hour.as_ref()?),
        (thresholds.weekly, windows.weekly.as_ref()?),
        (thresholds.monthly, windows.monthly.as_ref()?),
    ];
    let mut margins = [0.0; 3];
    for (index, (threshold, reading)) in values.into_iter().enumerate() {
        if !threshold.is_finite()
            || !(0.0..=100.0).contains(&threshold)
            || !reading.used_percent.is_finite()
        {
            return None;
        }
        margins[index] = threshold - reading.used_percent;
    }
    let margin = margins.iter().copied().fold(f64::INFINITY, f64::min);
    let facts = go_selection::paid_score(
        margin,
        turn_cost,
        go_selection::Workload {
            active_paid: workload.active_paid,
            awaiting_reflection_paid: workload.awaiting_reflection_paid,
            free: workload.free,
        },
        historical_paid,
    );
    Some(HeadroomFacts {
        margins,
        margin,
        turn_cost: facts.k,
        active_paid: facts.active_paid,
        awaiting_reflection_paid: facts.awaiting_reflection_paid,
        unobserved: facts.unobserved,
        score: facts.score,
        positive: facts.score > 0.0,
    })
}

#[cfg(test)]
mod tests;
