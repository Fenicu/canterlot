use canterlot_proto::OWNER_RECLAIMED;
use canterlot_proto::worker::v1::{Instructions, StartExecution};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    delivery::LockedQueue,
    events::{self, NewEvent, Scope},
    model::{CompactionProgress, ExecutionState, HoldReason, PauseReason, RunSlot},
};

#[derive(Debug, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct StartedExecution {
    pub execution_id: Uuid,
    pub generation: i64,
    pub command_id: Uuid,
}

#[derive(Debug, Error)]
pub enum ExecutionError {
    #[error("idempotency conflict")]
    IdempotencyConflict,
    #[error("execution {execution_id} is already live")]
    AlreadyLive { execution_id: Uuid },
    #[error("conversation not found")]
    ConversationNotFound,
    #[error("conversation closed")]
    ConversationClosed,
    /// Исполнение на раннере не стартует: сессий на раннерах нет.
    #[error("machine is a runner")]
    MachineIsRunner,
    /// Служебный разговор облачных карточек не принимает сообщений и ходов.
    #[error("system conversation")]
    SystemConversation,
    /// Вход провайдера модели потерян: старт и продолжение отказывают, пока воркер не снимет пометку.
    #[error("harness auth required")]
    HarnessAuthRequired,
    #[error("worktree already removed")]
    WorktreeRemoved,
    /// Запуску Codex нужна песочница (`read_only` или боковая копия), а на машине она не
    /// работает.
    #[error("codex sandbox unavailable")]
    CodexSandboxUnavailable,
    /// Боковой чат ждёт родителя: его откат не засеян или у него нет записи для форка.
    #[error("parent has no session to fork yet")]
    ParentRewinding,
    /// Строка пары провайдера, нужной старту, занята, а ждать её под очередью нельзя.
    /// Старт ещё ничего не изменил: транзакцию повторяют или запуск откладывают.
    #[error("provider row is busy")]
    ProviderBusy,
    /// Первый ввод нативной ветки мог уйти, а своя родная сессия ещё неизвестна: новый
    /// старт поднял бы пустую сессию и повторил ввод. Это сообщённый сбой восстановления,
    /// а не повод форкать источник заново.
    #[error("branch delivery is unconfirmed")]
    BranchUnconfirmed,
    /// Разговор — защищённая родная копия: обычный запуск запрещён независимо от
    /// источника и возможностей машины, пока не появится отдельная выдача.
    #[error("guarded copy is protected")]
    GuardedCopy,
    /// Именованный чат Go запускается только через явную привязанную команду старта.
    #[error("named go binding required")]
    NamedBindingRequired,
    #[error("invalid execution transition from {from:?} to {to:?}")]
    InvalidTransition {
        from: ExecutionState,
        to: ExecutionState,
    },
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}
impl From<crate::idempotency::IdempotencyConflict> for ExecutionError {
    fn from(_: crate::idempotency::IdempotencyConflict) -> Self {
        Self::IdempotencyConflict
    }
}

pub async fn start_with_key(
    pool: &PgPool,
    owner: Uuid,
    id: Uuid,
    key: &str,
    options: (bool, bool),
    correlation: Uuid,
    #[cfg(feature = "fault-injection")] faults: &crate::fault_injection::Faults,
) -> Result<StartedExecution, ExecutionError> {
    let (resume, continue_queue) = options;
    let owned: bool = sqlx::query_scalar(
        "select exists(select 1 from conversations where id=$1 and owner_id=$2 and trashed_at is null)",
    )
    .bind(id)
    .bind(owner)
    .fetch_one(pool)
    .await?;
    if !owned {
        return Err(ExecutionError::ConversationNotFound);
    }
    #[cfg(feature = "fault-injection")]
    let faults = faults.clone();
    let operation = if resume { "resume" } else { "start_execution" };
    let request = json!({"conversation_id":id,"continue_queue":continue_queue});
    Ok(crate::idempotency::run_in_tx(
        pool,
        owner,
        key,
        operation,
        &request,
        Some(id),
        move |conn| {
            Box::pin(async move {
                let started = start_in_tx(conn, owner, id, correlation).await?;
                #[cfg(feature = "fault-injection")]
                if resume {
                    faults
                        .pause(crate::fault_injection::Point::ResumeAfterStart)
                        .await;
                    if faults.take_drop(
                        crate::fault_injection::Point::ResumeAfterStart,
                        &id.to_string(),
                    ) {
                        return Err(ExecutionError::Db(sqlx::Error::InvalidArgument(
                            "resume fault".into(),
                        )));
                    }
                }
                if continue_queue {
                    crate::delivery::control::continue_queue_in_tx(conn, owner, id, correlation)
                        .await
                        .map_err(|e| match e {
                            crate::delivery::control::ControlError::Db(e) => ExecutionError::Db(e),
                            _ => ExecutionError::ConversationNotFound,
                        })?;
                }
                Ok::<_, ExecutionError>(started)
            })
        },
    )
    .await?
    .value)
}

pub async fn start(
    pool: &PgPool,
    owner_id: Uuid,
    conversation_id: Uuid,
    correlation_id: Uuid,
) -> Result<StartedExecution, ExecutionError> {
    crate::db::in_tx(pool, move |conn| {
        Box::pin(
            async move { start_in_tx(&mut *conn, owner_id, conversation_id, correlation_id).await },
        )
    })
    .await
}

macro_rules! resumable_native {
    () => {
        "select e.native_conversation_id from executions e where e.conversation_id=$1 and e.native_conversation_id is not null and not exists(select 1 from conversation_rewinds r where r.conversation_id=e.conversation_id and r.state<>'undone' and r.fence_generation>=e.generation) and exists(select 1 from inputs i join commands c on c.id=i.command_id where c.execution_id=e.id and i.state='accepted') order by e.generation desc limit 1"
    };
}

/// Беседа, которую можно продолжить: CLI записывает её только после хода, без него `--resume`
/// отказывает. Значение решает и запуск, и подпись действия, поэтому старт и возобновление едины.
/// Родные сессии за забором отката (поколение не старше его `fence_generation`) не продолжаются.
/// Это же единственный источник родной сессии родителя для форка бокового чата.
pub async fn resumable_native_id(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    Ok(sqlx::query_scalar(resumable_native!())
        .bind(conversation_id)
        .fetch_optional(conn)
        .await?
        .flatten())
}

/// Что копия видит у родителя при своём старте.
pub(crate) struct ForkSource {
    /// Откат родителя не засеян: копия ждёт.
    pub rewinding: bool,
    pub native: Option<String>,
}

/// Рецепт нативного форка «Ветки отсюда»: родная сессия источника и точка разреза.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ForkRecipe {
    pub harness: String,
    pub native_session_id: String,
    pub cut: String,
}

impl ForkRecipe {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "harness": self.harness,
            "native_session_id": self.native_session_id,
            "cut": self.cut,
        })
    }

    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        Some(Self {
            harness: value.get("harness")?.as_str()?.to_owned(),
            native_session_id: value.get("native_session_id")?.as_str()?.to_owned(),
            cut: value.get("cut")?.as_str()?.to_owned(),
        })
    }
}

/// Что делать со стартом ветки, чей рецепт форка ещё не израсходован.
enum PendingFork {
    /// Рецепт сохранён: пересоздание старта идёт по нему же.
    Recipe(ForkRecipe),
    /// Первый ввод мог уйти, а своя родная сессия ещё неизвестна. Новый старт дал бы
    /// пустую сессию и повторную передачу, поэтому он отказывает.
    Unconfirmed,
    /// Ветки нет или её рецепт уже не нужен.
    None,
}

/// Рецепт ветки, чей первый ввод ещё не принят: пересоздание старта идёт по нему же.
/// Расход рецепта отмечается отдельно от недоставки: принятый ввод закрывает рецепт, а
/// передача и неподтверждённый приём закрывают новый старт.
async fn pending_branch(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<PendingFork, sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct PendingRow {
        fork_harness: Option<String>,
        fork_native_session_id: Option<String>,
        fork_cut: Option<String>,
        consumed: bool,
        unconfirmed: bool,
    }
    let row: Option<PendingRow> = sqlx::query_as(
        "select b.fork_harness,b.fork_native_session_id,b.fork_cut,
                b.fork_consumed
                  or exists(select 1 from inputs i
                              join commands c on c.id=i.command_id
                              join executions e on e.id=c.execution_id
                             where i.state='accepted'
                               and e.conversation_id=b.conversation_id
                               and e.fork_recipe is not null) consumed,
                exists(select 1 from inputs i
                         join commands c on c.id=i.command_id
                         join executions e on e.id=c.execution_id
                        where e.conversation_id=$1
                          and i.state in ('transmitting','acceptance_unconfirmed')) unconfirmed
           from conversation_branches b
          where b.conversation_id=$1 and b.start_path='native'",
    )
    .bind(conversation_id)
    .fetch_optional(conn)
    .await?;
    let Some(row) = row else {
        return Ok(PendingFork::None);
    };
    // Рецепт израсходован приёмом: даже если родная сессия ребёнка больше не продолжается
    // (откат), новый форк источника исполнил бы первый ввод второй раз. Ветка идёт текстом.
    if row.consumed {
        return Ok(PendingFork::None);
    }
    if row.unconfirmed {
        return Ok(PendingFork::Unconfirmed);
    }
    let recipe = (|| {
        Some(ForkRecipe {
            harness: row.fork_harness.filter(|value| !value.is_empty())?,
            native_session_id: row
                .fork_native_session_id
                .filter(|value| !value.is_empty())?,
            cut: row.fork_cut.filter(|value| !value.is_empty())?,
        })
    })();
    Ok(recipe.map_or(PendingFork::None, PendingFork::Recipe))
}

/// Состояние отката и родная сессия родителя одним запросом, то есть одним снимком, и без
/// замков на строках родителя. Граница «до отката или после» — это чтение: старт, не увидевший
/// отката, считается созданным раньше него и форкает прежнюю запись, даже если откат
/// зафиксирован прежде, чем старт записал свою команду.
pub(crate) async fn fork_source(
    conn: &mut PgConnection,
    parent_id: Uuid,
) -> Result<ForkSource, sqlx::Error> {
    let (rewinding, native): (bool, Option<String>) = sqlx::query_as(concat!(
        "select exists(select 1 from conversation_rewinds
           where conversation_id=$1 and state in ('pending','dispatched')), (",
        resumable_native!(),
        ")"
    ))
    .bind(parent_id)
    .fetch_one(conn)
    .await?;
    Ok(ForkSource { rewinding, native })
}

/// Запуск для пути, который ещё не держит очередь разговора: сначала строка пары провайдера
/// (ожиданием, в обычном порядке), затем сам запуск.
pub async fn start_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    correlation_id: Uuid,
) -> Result<StartedExecution, ExecutionError> {
    share_provider_in_tx(conn, owner_id, conversation_id).await?;
    start_held_in_tx(conn, owner_id, conversation_id, correlation_id).await
}

/// Запуск для пути, который уже может держать очередь: строку пары он взял раньше неё
/// ([`share_provider_in_tx`]) или обходится без ожидания.
pub(crate) async fn start_held_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    correlation_id: Uuid,
) -> Result<StartedExecution, ExecutionError> {
    start_in_tx_with_native(conn, owner_id, conversation_id, correlation_id, None, None).await
}

/// Строка пары провайдера раньше очереди: путь, который держит очередь и потом запускает
/// исполнение, берёт её этой функцией сначала.
pub(crate) async fn share_provider_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let found: Option<(Uuid, String, String, Option<serde_json::Value>)> = sqlx::query_as(
        "select machine_id, harness, model, pending_settings from conversations
          where id=$1 and owner_id=$2",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((machine_id, harness, current, pending)) = found else {
        return Ok(());
    };
    let mut pairs = std::collections::BTreeSet::new();
    let snapshot = {
        let mut value = None;
        for _ in 0..4 {
            if let Some(snapshot) =
                crate::quota_snapshot::load_snapshot_guarded_in_tx(&mut *conn, owner_id).await?
            {
                value = Some(snapshot);
                break;
            }
        }
        value
    };
    if let Some(snapshot) = snapshot {
        let pending_model = pending
            .as_ref()
            .and_then(|value| value.get("model"))
            .and_then(serde_json::Value::as_str)
            .filter(|model| !model.is_empty());
        for (model, pending) in [
            (current.as_str(), false),
            (pending_model.unwrap_or(&current), pending_model.is_some()),
        ] {
            let delivery = crate::limits_exemption::resolve_command_from_snapshot(
                &snapshot, owner_id, machine_id, &harness, model, pending,
            );
            match &delivery.identity {
                crate::quota_identity::QuotaIdentity::Subscription { pair, .. } => {
                    pairs.insert((pair.subscription.clone(), pair.account.clone()));
                }
                crate::quota_identity::QuotaIdentity::LegacyUnknown { .. } => {
                    if let Some(provider) = canterlot_proto::harness::provider_of(&harness) {
                        pairs.insert((provider.to_owned(), delivery.account.clone()));
                    }
                }
                _ => {}
            }
        }
    } else if let Some(provider) = canterlot_proto::harness::provider_of(&harness) {
        let account = crate::limits::harness_account(conn, machine_id, &harness).await?;
        pairs.insert((provider.to_owned(), account));
    }
    for (provider, account) in pairs {
        crate::limits::share_provider(conn, &provider, &account).await?;
    }
    Ok(())
}

/// Строка пары без ожидания: уже взятая своей транзакцией или свободная. `false` — она занята
/// либо её ещё нет: своя вставка ждала бы ту, что заводит строку прямо сейчас.
async fn stable_execution_snapshot(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<Option<crate::quota_identity::QuotaSnapshot>, sqlx::Error> {
    for _ in 0..4 {
        if let Some(snapshot) =
            crate::quota_snapshot::load_snapshot_guarded_in_tx(&mut *conn, owner_id).await?
        {
            return Ok(Some(snapshot));
        }
    }
    Ok(None)
}

pub(crate) async fn try_share_provider(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from provider_limits where provider=$1 and account=$2
                       for share skip locked)",
    )
    .bind(provider)
    .bind(account)
    .fetch_one(conn)
    .await
}

/// Копию убирают или уже убрали.
pub(crate) fn worktree_gone(worktree: &serde_json::Value) -> bool {
    worktree["state"]
        .as_str()
        .is_some_and(|state| !matches!(state, "active" | "dirty"))
}

/// `native_override` — новая сессия продолжает готовую историю: её беседа известна
/// до первого хода, и `--resume` получает именно этот идентификатор.
///
/// `fork` — рецепт нативного форка «Ветки отсюда» на первом старте. Если его нет, но у
/// ветки ещё не принят первый ввод, рецепт берётся из записи о ветвлении: пересоздание
/// старта до передачи идёт строго по тому же рецепту. После приёма ввода рецепт не
/// предлагается никогда — продолжается родная сессия самой ветки.
///
/// Строку пары провайдера вызывающий уже взял. Учётная запись могла смениться между его
/// чтением и замком, поэтому здесь она читается заново и берётся только без ожидания: под
/// очередью новую пару ждать нельзя.
#[allow(clippy::too_many_arguments)]
pub async fn start_in_tx_with_native(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    correlation_id: Uuid,
    native_override: Option<&str>,
    fork: Option<&ForkRecipe>,
) -> Result<StartedExecution, ExecutionError> {
    start_in_tx_with_native_impl(
        conn,
        owner_id,
        conversation_id,
        correlation_id,
        native_override,
        fork,
        StartMode::Ordinary,
    )
    .await
    .map(|(started, _)| started)
}

/// Продолжение после входа OpenCode: пометка потерянного входа могла ещё не сойти с
/// отчёта воркера, но вход уже завершён, и это право даёт именно он.
pub(crate) async fn start_held_for_login_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    correlation_id: Uuid,
) -> Result<StartedExecution, ExecutionError> {
    start_in_tx_with_native_impl(
        conn,
        owner_id,
        conversation_id,
        correlation_id,
        None,
        None,
        StartMode::AfterLogin,
    )
    .await
    .map(|(started, _)| started)
}

/// Явный запуск именованного чата Go: вызывающий уже проверил точную привязку
/// и записывает её в той же транзакции. Обычный путь этот вход не получает.
pub(crate) async fn start_named_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    correlation_id: Uuid,
) -> Result<StartedExecution, ExecutionError> {
    start_in_tx_with_native_impl(
        conn,
        owner_id,
        conversation_id,
        correlation_id,
        None,
        None,
        StartMode::Managed,
    )
    .await
    .map(|(started, _)| started)
}

pub(crate) async fn prepare_go_native_start_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    correlation_id: Uuid,
    parent: Option<Uuid>,
    resume: Option<&str>,
) -> Result<(StartedExecution, StartExecution), ExecutionError> {
    let (started, body) = start_in_tx_with_native_impl(
        conn,
        owner_id,
        conversation_id,
        correlation_id,
        resume,
        None,
        StartMode::PrepareGoNative {
            parent,
            resume: resume.is_some(),
        },
    )
    .await?;
    let body = body.ok_or_else(|| sqlx::Error::Protocol("missing prepared Go Start".into()))?;
    Ok((started, body))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StartMode {
    Ordinary,
    AfterLogin,
    Managed,
    PrepareGoNative { parent: Option<Uuid>, resume: bool },
}

async fn start_in_tx_with_native_impl(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    correlation_id: Uuid,
    native_override: Option<&str>,
    fork: Option<&ForkRecipe>,
    mode: StartMode,
) -> Result<(StartedExecution, Option<StartExecution>), ExecutionError> {
    let named_internal = matches!(mode, StartMode::Managed | StartMode::PrepareGoNative { .. });
    let found: Option<(String, Uuid, String)> = sqlx::query_as(
        "select c.harness, c.machine_id, m.role from conversations c join machines m on m.id = c.machine_id
         where c.id=$1 and c.owner_id=$2 and c.trashed_at is null",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    if found.as_ref().is_some_and(|(harness, _, _)| {
        harness == crate::session_tools::cloud_propose::SYSTEM_HARNESS
    }) {
        return Err(ExecutionError::SystemConversation);
    }
    if found
        .as_ref()
        .is_some_and(|(_, _, role)| role == crate::machines::ROLE_RUNNER)
    {
        return Err(ExecutionError::MachineIsRunner);
    }
    if !named_internal
        && found.is_some()
        && crate::go_named::is_named_conversation_in_tx(&mut *conn, conversation_id).await?
    {
        return Err(ExecutionError::NamedBindingRequired);
    }
    // Строки старых и новых эффективных пар берутся до очереди и без ожидания:
    // возобновление и вход в резерв сериализуются с правилом резерва.
    if found.is_some() && !named_internal {
        let mut candidates = std::collections::BTreeSet::new();
        let deliveries = [
            crate::limits_exemption::confirmed_resolved_in_tx(&mut *conn, conversation_id)
                .await
                .map_err(ExecutionError::Db)?,
            crate::limits_exemption::next_resolved_in_tx(&mut *conn, conversation_id)
                .await
                .map_err(ExecutionError::Db)?,
        ];
        for delivery in deliveries.into_iter().flatten() {
            match &delivery.identity {
                crate::quota_identity::QuotaIdentity::Subscription { pair, .. } => {
                    candidates.insert((pair.subscription.clone(), pair.account.clone()));
                }
                crate::quota_identity::QuotaIdentity::LegacyUnknown { .. } => {
                    if let Some(provider) = canterlot_proto::harness::provider_of(&delivery.harness)
                    {
                        candidates.insert((provider.to_owned(), delivery.account.clone()));
                    }
                }
                _ => {}
            }
        }
        for (provider, account) in candidates {
            if !try_share_provider(conn, &provider, &account).await? {
                return Err(ExecutionError::ProviderBusy);
            }
        }
    }
    let mut queue: LockedQueue = sqlx::query_as(
        "select * from queue_state
         where conversation_id = $1 for update",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(ExecutionError::ConversationNotFound)?;
    let row = sqlx::query(
        "select * from conversations where id=$1 and owner_id=$2 and trashed_at is null",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(ExecutionError::ConversationNotFound)?;
    use sqlx::Row;
    let machine_id: Uuid = row.try_get("machine_id")?;
    // Защищённая копия под очередью: запуск запрещается до любых изменений разговора,
    // а очередь держит регистрацию от гонки между проверкой и стартом.
    match crate::guarded_copy::refuse_if_guarded_in_tx(&mut *conn, conversation_id).await {
        Ok(()) => {}
        Err(crate::guarded_copy::GuardedCopyError::Protected) => {
            return Err(ExecutionError::GuardedCopy);
        }
        Err(crate::guarded_copy::GuardedCopyError::Db(error)) => {
            return Err(ExecutionError::Db(error));
        }
        Err(other) => return Err(ExecutionError::Db(other.into())),
    }
    // Пометка потерянного входа проверяется под очередью: HTTP мог прочитать её до
    // ожидания, а сообщение владельца запускает исполнение вообще без HTTP-проверки.
    // Продолжение после завершённого входа — исключение: право даёт сам вход.
    if !named_internal
        && mode != StartMode::AfterLogin
        && crate::opencode_login::model_auth_required_in_tx(
            &mut *conn,
            machine_id,
            &row.try_get::<String, _>("harness")?,
            &row.try_get::<String, _>("model")?,
        )
        .await?
    {
        return Err(ExecutionError::HarnessAuthRequired);
    }
    let preset_ref: String = row.try_get("instruction_profile")?;
    let preset_revision: Option<i64> = row.try_get("instruction_preset_revision")?;
    // Сессия, созданная без старта, закрепляет версию первым запуском, а не созданием.
    let first_start: bool =
        sqlx::query_scalar("select not exists(select 1 from executions where conversation_id=$1)")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    let resolved = crate::presets::resolve_in_tx(
        &mut *conn,
        owner_id,
        &crate::presets::PresetRef::parse(&preset_ref)
            .map_err(|_| ExecutionError::ConversationNotFound)?,
        preset_revision.filter(|_| !first_start),
    )
    .await
    .map_err(|_| ExecutionError::ConversationNotFound)?;
    let instructions = serde_json::json!({
        "mode": resolved.mode,
        "preset_id": resolved.preset_id.map(|id| id.to_string()).unwrap_or_default(),
        "revision": resolved.revision.unwrap_or(0),
        "title": resolved.title,
        "text": resolved.text.unwrap_or_default(),
    });
    let native = match native_override {
        Some(native) => Some(native.to_owned()),
        None => resumable_native_id(&mut *conn, conversation_id).await?,
    };
    // Своя родная сессия уже есть: рецепт форка больше не нужен. Иначе — явный рецепт
    // создания или сохранённый веткой до приёма первого ввода. Если первый ввод мог уйти,
    // а своей сессии ещё нет, новый старт невозможен: он был бы пустой сессией и повторной
    // передачей.
    let fork_recipe = match (&native, fork) {
        (Some(_), _) => None,
        (None, Some(recipe)) => Some(recipe.clone()),
        (None, None) => match pending_branch(&mut *conn, conversation_id).await? {
            PendingFork::Recipe(recipe) => Some(recipe),
            PendingFork::Unconfirmed => return Err(ExecutionError::BranchUnconfirmed),
            PendingFork::None => None,
        },
    };
    if queue.closed {
        return Err(ExecutionError::ConversationClosed);
    }
    // Копию убирают или уже убрали: запуск в ней создал бы пустой каталог вместо работы.
    let worktree = row.try_get::<Option<serde_json::Value>, _>("worktree")?;
    if worktree.as_ref().is_some_and(worktree_gone) {
        return Err(ExecutionError::WorktreeRemoved);
    }
    if let Some((execution_id, _, _)) = live(conn, conversation_id).await? {
        return Err(ExecutionError::AlreadyLive { execution_id });
    }
    // У Stop и обычного запуска та же очередь. После остановки нативный
    // чат всё ещё закреплён за подготовленным профилем, продолжение отдельно.
    if !first_start
        && !matches!(
            mode,
            StartMode::PrepareGoNative {
                parent: None,
                resume: true
            }
        )
        && sqlx::query_scalar(
            "select exists(select 1 from executions e
                where e.conversation_id=$1 and go_native_execution_pinned(e.id))",
        )
        .bind(conversation_id)
        .fetch_one(&mut *conn)
        .await?
    {
        return Err(ExecutionError::NamedBindingRequired);
    }
    let fork = match row.try_get::<Option<Uuid>, _>("side_of")? {
        Some(parent) => {
            let source = fork_source(conn, parent).await?;
            // Без записи родителя форкать нечего, а запуск без форка потерял бы его историю:
            // свежая сессия после отката могла засеяться, не сообщив своей записи.
            match source.native.filter(|native| !native.is_empty()) {
                Some(native) if !source.rewinding => Some((parent, native)),
                _ => return Err(ExecutionError::ParentRewinding),
            }
        }
        None => None,
    };
    // Создание и смена режима проверяют песочницу в свой момент, а машина могла потерять её
    // позже: сохранённый `read_only` и боковая копия сверяются с отчётом перед самым запуском.
    // Отказ идёт раньше любых изменений разговора, откатывать после него нечего.
    refuse_missing_sandbox(
        conn,
        conversation_id,
        machine_id,
        &row.try_get::<String, _>("harness")?,
        fork.is_some(),
        correlation_id,
    )
    .await?;
    if resolved.revision != preset_revision {
        crate::conversations::pin_preset_revision_in_tx(
            conn,
            conversation_id,
            resolved.revision,
            correlation_id,
        )
        .await?;
    }
    if !named_internal {
        crate::conversations::promote_pending_for_launch_in_tx(
            conn,
            conversation_id,
            correlation_id,
        )
        .await?;
    }
    let (model, effort, permission_mode): (String, String, String) =
        sqlx::query_as("select model, effort, permission_mode from conversations where id = $1")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    // Именованный старт идёт в сохранённой привязке: ожидаемая смена модели или
    // усилия остаётся в связанной команде ввода и применяется после её принятия.
    // Запуск несёт действующие настройки, включая только что подтверждённую смену модели.
    // Подтверждённый id доказан каталогом при выборе: его пропажа из карточки машины
    // запуск не отменяет, а решение об удержаниях читает один снимок владельца.
    // Именованный запуск не связан со старым владельцем и его строкой пары.
    let legacy_delivery = if named_internal {
        None
    } else {
        let harness: String = row.try_get("harness")?;
        let Some(snapshot) = stable_execution_snapshot(&mut *conn, owner_id)
            .await
            .map_err(ExecutionError::Db)?
        else {
            return Err(ExecutionError::ProviderBusy);
        };
        let delivery = crate::limits_exemption::resolve_command_from_snapshot(
            &snapshot, owner_id, machine_id, &harness, &model, false,
        );
        match &delivery.identity {
            crate::quota_identity::QuotaIdentity::Subscription { pair, .. } => {
                if !try_share_provider(conn, &pair.subscription, &pair.account).await? {
                    return Err(ExecutionError::ProviderBusy);
                }
            }
            crate::quota_identity::QuotaIdentity::LegacyUnknown { .. } => {
                if let Some(provider) = canterlot_proto::harness::provider_of(&harness)
                    && !try_share_provider(conn, provider, &delivery.account).await?
                {
                    return Err(ExecutionError::ProviderBusy);
                }
            }
            _ => {}
        }
        Some((snapshot, delivery))
    };
    if !named_internal {
        crate::crunch::reconcile_exemption_in_tx(conn, conversation_id, &mut queue, correlation_id)
            .await?;
    }
    // Сессии до выбора режима в форме хранят пустоту: воркер принимает только явный режим.
    let permission_mode = if permission_mode.is_empty() {
        "owner".to_owned()
    } else {
        permission_mode
    };
    let parent = row.try_get::<Option<Uuid>, _>("parent_conversation_id")?;
    let spawn_depth = row.try_get::<i32, _>("spawn_depth")?;
    let mut prepared = if let StartMode::PrepareGoNative {
        parent: expected_parent,
        resume,
    } = mode
    {
        if first_start == resume
            || resolved.mode != "clean"
            || native.is_some() != resume
            || (resume && (parent.is_some() || native.as_deref() == Some("")))
            || fork_recipe.is_some()
            || fork.is_some()
            || worktree.is_some()
            || parent != expected_parent
            || (spawn_depth > 0) != expected_parent.is_some()
        {
            return Err(sqlx::Error::Protocol("invalid prepared Go Start context".into()).into());
        }
        Some(StartExecution {
            conversation_id: conversation_id.to_string(),
            native_conversation_id: native.clone().unwrap_or_default(),
            harness: row.try_get("harness")?,
            workdir: row.try_get("workdir")?,
            model: model.clone(),
            effort: effort.clone(),
            permission_mode: permission_mode.clone(),
            instructions: Some(Instructions {
                mode: resolved.mode.to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        })
    } else {
        None
    };
    let generation: i64 = sqlx::query_scalar(
        "select coalesce(max(generation), 0) + 1 from executions where conversation_id = $1",
    )
    .bind(conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    let started = StartedExecution {
        execution_id: Uuid::now_v7(),
        generation,
        command_id: Uuid::now_v7(),
    };
    // Только теперь отказов больше не будет: серия отказов прежнего процесса к новому
    // не относится. До этой точки отказ оставляет её как была.
    crate::delivery::repeated_failure::reset_streak_in_tx(conn, &mut queue)
        .await
        .map_err(ExecutionError::Db)?;
    // Любой запуск заменяет отложенный. Раз тот ждал, паузы, объяснённые остановкой машины,
    // снимаются вместе с ним: иначе вопрос, ради которого будили, остался бы в очереди.
    let deferred = sqlx::query(
        "update executions set restart_due=false where conversation_id=$1 and restart_due",
    )
    .bind(conversation_id)
    .execute(&mut *conn)
    .await?
    .rows_affected()
        > 0;
    let rebooted: bool = deferred
        && sqlx::query_scalar(
            "select coalesce((select state='stopped'
                               and outcome in ('machine_rebooted','machine_shutdown')
                 from executions where conversation_id=$1
                order by generation desc limit 1), false)",
        )
        .bind(conversation_id)
        .fetch_one(&mut *conn)
        .await?;
    sqlx::query(
        "insert into executions (id, conversation_id, generation, state, native_conversation_id,
                                 fork_recipe)
         values ($1, $2, $3, 'created', $4, $5)",
    )
    .bind(started.execution_id)
    .bind(conversation_id)
    .bind(generation)
    .bind(&native)
    .bind(
        fork_recipe
            .as_ref()
            .map(|recipe| sqlx::types::Json(recipe.to_json())),
    )
    .execute(&mut *conn)
    .await?;
    let mut payload = json!({"harness": row.try_get::<String,_>("harness")?, "workdir": row.try_get::<String,_>("workdir")?,
        "model":model,"effort":effort,"permission_mode":permission_mode,"instructions":instructions,
        "native_conversation_id":native});
    if let Some(recipe) = &fork_recipe {
        payload["fork_recipe"] = recipe.to_json();
    }
    // Делегированной сессию делает глубина, а не родитель: потомок удалённого родителя остаётся таким.
    let delegated = parent.is_some() || spawn_depth > 0;
    if delegated {
        payload["isolate_mcp"] = json!(true);
        // null — владелец не трогал переключатели: воркер берёт worker.toml.
        let delegate: Option<Vec<String>> =
            sqlx::query_scalar("select delegate_mcp_servers from machines where id=$1")
                .bind(machine_id)
                .fetch_one(&mut *conn)
                .await?;
        if let Some(names) = &delegate {
            payload["delegate_mcp_servers"] = json!(names);
        }
        if let Some(start) = &mut prepared {
            start.isolate_mcp = true;
            start.delegate_mcp =
                delegate.map(|names| canterlot_proto::worker::v1::McpDelegation { names });
        }
    }
    // Агентское расписание: хаб отнёс каталог к области памяти по тексту пути, поэтому воркер
    // сверяет его с каноническим видом так же, как для запуска с другой машины.
    if row.try_get::<bool, _>("canonical_workdir")? {
        payload["remote"] = json!(true);
    }
    // Запуск по просьбе сессии с другой машины: воркер сверяет каталоги с каноническими, потому что
    // область памяти потомка хаб проверил по тексту пути. Флаг ставится при каждом старте.
    if let Some(parent) = parent {
        let remote: Option<bool> =
            sqlx::query_scalar("select machine_id <> $2 from conversations where id=$1")
                .bind(parent)
                .bind(machine_id)
                .fetch_optional(&mut *conn)
                .await?;
        if remote == Some(true) {
            payload["remote"] = json!(true);
            if let Some(start) = &mut prepared {
                start.remote = true;
            }
        }
    }
    // Согласие на подсказку в основном ответе действует со следующего исполнения.
    // Боковой чат и делегат его не получают; защищённая копия и системный разговор
    // отказываются выше. Перед отправкой хаб сверит ревизию ещё раз.
    if fork.is_none()
        && let Some(revision) = crate::suggestion_consent::start_revision(
            conn,
            owner_id,
            &row.try_get::<String, _>("harness")?,
            delegated,
        )
        .await?
    {
        payload["inline_suggestion_revision"] = json!(revision);
    }
    if crate::prompt_suggestions::enabled_for_start(
        conn,
        owner_id,
        &row.try_get::<String, _>("harness")?,
        delegated,
    )
    .await?
    {
        payload["prompt_suggestions"] = json!(true);
    }
    if crate::memory::auto_memory::disabled_for_start(
        conn,
        owner_id,
        &row.try_get::<String, _>("harness")?,
    )
    .await?
    {
        payload["disable_claude_auto_memory"] = json!(true);
    }
    if let Some(worktree) = worktree {
        payload["worktree"] = json!({
            "source_workdir": worktree["source_workdir"],
            "branch": worktree["branch"],
            "base": worktree["base"],
        });
    }
    // Положительное происхождение Codex multiple-choice: только обычный корневой
    // разговор владельца, без делегата, боковой копии, форка и отката. Старый хаб
    // это поле не знает, а старый воркер без возможности его не получает.
    if row.try_get::<String, _>("harness")? == "codex"
        && fork.is_none()
        && fork_recipe.is_none()
        && !delegated
        && row.try_get::<Option<Uuid>, _>("side_of")?.is_none()
        && crate::multiple_choice::eligible_in_tx(conn, conversation_id).await?
    {
        payload["multiple_choice_root"] = json!(true);
    }
    // Боковой чат: read-only форк от текущей нативной записи родителя. Поля собираются
    // здесь, потому что нативный id читается заново при каждом старте.
    if let Some((parent_id, parent_native)) = fork {
        let mut side_instructions = payload["instructions"].clone();
        crate::side::prepare_start_in_tx(
            conn,
            conversation_id,
            parent_id,
            parent_native,
            &mut side_instructions,
            &mut payload,
        )
        .await?;
        payload["instructions"] = side_instructions;
    }
    if prepared.is_none() {
        sqlx::query(
            "insert into commands (id, machine_id, conversation_id, execution_id,
                                   execution_generation, kind, payload, delivery_state)
             values ($1, $2, $3, $4, $5, 'start_execution', $6, 'pending')",
        )
        .bind(started.command_id)
        .bind(machine_id)
        .bind(conversation_id)
        .bind(started.execution_id)
        .bind(generation)
        .bind(payload)
        .execute(&mut *conn)
        .await?;
        sqlx::query("select pg_notify('canterlot_outbox', $1::text)")
            .bind(machine_id.to_string())
            .execute(&mut *conn)
            .await?;
    }
    // Живое исполнение не бывает усыплённым, кто бы его ни запустил.
    let pauses = queue.pause_reasons.0.len();
    queue.pause_reasons.0.retain(|reason| match reason {
        PauseReason::Hibernated => false,
        PauseReason::ProcessExited | PauseReason::OwnerLost => !rebooted,
        _ => true,
    });
    let woken = queue.pause_reasons.0.len() != pauses;
    queue
        .hold_reasons
        .0
        .retain(|r| *r != HoldReason::NoLiveExecution);
    add_once(&mut queue.hold_reasons.0, HoldReason::ExecutionStarting);
    if let Some((snapshot, delivery)) = &legacy_delivery {
        let now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&mut *conn)
            .await?;
        if !crate::quota_snapshot::snapshot_still_current_in_tx(&mut *conn, snapshot)
            .await
            .map_err(ExecutionError::Db)?
        {
            return Err(ExecutionError::ProviderBusy);
        }
        for hold in crate::crunch::initial_holds_for_delivery_in_tx(
            conn,
            owner_id,
            conversation_id,
            delivery,
            now,
        )
        .await?
        {
            if !queue.hold_reasons.0.iter().any(|h| h.same_reserve(&hold)) {
                queue.hold_reasons.0.push(hold);
            }
        }
    }
    queue
        .save(
            conn,
            &queue.slot()?,
            Some(started.execution_id),
            correlation_id,
        )
        .await?;
    let go = crate::go_named::account_confirmation_in_tx(&mut *conn, conversation_id)
        .await?
        .0
        .map(|account| (account, false));
    events::append(
        conn,
        state_event(
            conversation_id,
            started.execution_id,
            generation,
            ExecutionState::Created,
            None,
            correlation_id,
            go,
        ),
    )
    .await?;
    if woken {
        events::append(
            conn,
            NewEvent {
                scope: Scope::Conversation {
                    id: conversation_id,
                },
                kind: "queue_resumed",
                conversation_id: Some(conversation_id),
                execution_id: None,
                payload: json!({"pause_reasons": queue.pause_reasons.0}),
                correlation_id,
            },
        )
        .await?;
    }
    Ok((started, prepared))
}

/// Отказ запуску, который по текущему отчёту машины не сможет работать без песочницы.
/// `fork` — боковая копия: адаптер форкает её в `read_only` при любом режиме разговора.
///
/// Ожидающее переключение в `read_only` отказывает само и остаётся ждать: отбросить его, как
/// прочие недоступные настройки, значило бы запустить сессию шире, чем просил владелец. В
/// остальных случаях берётся режим, с которым запуск уйдёт на самом деле: ожидающие настройки,
/// не прошедшие проверку, отбрасываются здесь же, и тогда действует прежний режим.
async fn refuse_missing_sandbox(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    machine_id: Uuid,
    harness: &str,
    fork: bool,
    correlation_id: Uuid,
) -> Result<(), ExecutionError> {
    let reason: String = sqlx::query_scalar(
        "select sandbox_unavailable from machine_harnesses where machine_id=$1 and harness=$2",
    )
    .bind(machine_id)
    .bind(harness)
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or_default();
    if reason.is_empty() {
        return Ok(());
    }
    let asked: Option<String> = sqlx::query_scalar(
        "select pending_settings->>'permission_mode' from conversations where id=$1",
    )
    .bind(conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    let mode = if fork || asked.as_deref() == Some("read_only") {
        "read_only".to_owned()
    } else {
        let (pending, _, _) =
            crate::conversations::revalidate_pending_in_tx(conn, conversation_id, correlation_id)
                .await?;
        match pending["permission_mode"].as_str() {
            Some(mode) => mode.to_owned(),
            None => {
                sqlx::query_scalar("select permission_mode from conversations where id=$1")
                    .bind(conversation_id)
                    .fetch_one(conn)
                    .await?
            }
        }
    };
    if crate::conversations::needs_missing_sandbox(harness, &mode, &reason) {
        return Err(ExecutionError::CodexSandboxUnavailable);
    }
    Ok(())
}

pub async fn set_state(
    pool: &PgPool,
    execution_id: Uuid,
    to: ExecutionState,
    outcome: Option<&str>,
    correlation_id: Uuid,
) -> Result<(), ExecutionError> {
    let outcome = outcome.map(str::to_owned);
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            set_state_in_tx(
                &mut *conn,
                execution_id,
                to,
                outcome.as_deref(),
                correlation_id,
            )
            .await
        })
    })
    .await
}

pub async fn set_state_in_tx(
    conn: &mut PgConnection,
    execution_id: Uuid,
    to: ExecutionState,
    outcome: Option<&str>,
    correlation_id: Uuid,
) -> Result<(), ExecutionError> {
    set_state_in_tx_inner(conn, execution_id, to, outcome, correlation_id, None).await
}

/// Переход к `running` по настоящему факту воркера: квитанция старта
/// записывается после проверки перехода и блокировки очереди, но до события.
pub(crate) async fn set_state_in_tx_with_start_receipt(
    conn: &mut PgConnection,
    execution_id: Uuid,
    to: ExecutionState,
    outcome: Option<&str>,
    correlation_id: Uuid,
    machine_id: Uuid,
) -> Result<(), ExecutionError> {
    set_state_in_tx_inner(
        conn,
        execution_id,
        to,
        outcome,
        correlation_id,
        Some(machine_id),
    )
    .await
}

async fn set_state_in_tx_inner(
    conn: &mut PgConnection,
    execution_id: Uuid,
    to: ExecutionState,
    outcome: Option<&str>,
    correlation_id: Uuid,
    start_receipt_machine: Option<Uuid>,
) -> Result<(), ExecutionError> {
    let mut queue: LockedQueue = sqlx::query_as(
        "select q.* from queue_state q join executions e on e.conversation_id = q.conversation_id
         where e.id = $1 for update of q",
    )
    .bind(execution_id)
    .fetch_one(&mut *conn)
    .await?;
    let (state, generation, hibernate_requested, retired_reason): (
        String,
        i64,
        bool,
        Option<String>,
    ) = sqlx::query_as(
        "select state, generation, hibernate_requested, retired_reason from executions
         where id = $1",
    )
    .bind(execution_id)
    .fetch_one(&mut *conn)
    .await?;
    let from = state
        .parse()
        .map_err(|error| sqlx::Error::Decode(Box::new(error)))?;
    if !legal_transition(from, to, outcome) {
        return Err(ExecutionError::InvalidTransition { from, to });
    }
    let reclaimed = outcome == Some(OWNER_RECLAIMED);
    let outcome = outcome.filter(|_| !reclaimed);
    // Усыпление — не сбой и не воля владельца остановить сессию: воркер сообщает
    // обычный `user_stop`, а хаб сохраняет отдельную причину, по которой PWA показывает
    // «усыплена», а следующее сообщение будит беседу.
    // Так же и остановка откатом: это не сбой и не воля владельца остановить сессию.
    let stored_outcome = match retired_reason.as_deref() {
        Some(retired)
            if to == ExecutionState::Stopped
                && !matches!(outcome, Some("machine_rebooted" | "machine_shutdown")) =>
        {
            Some(retired)
        }
        _ if to == ExecutionState::Stopped && hibernate_requested => Some("hibernated"),
        _ => outcome,
    };
    // Конец отгороженного исполнения не пауза очереди: его место займёт следующее.
    let retired = crate::rewinds::fenced(conn, execution_id).await?;
    // Следующий запуск меняет строку разговора: она берётся раньше первого события.
    if retired && matches!(to, ExecutionState::Stopped | ExecutionState::Failed) {
        crate::rewinds::lock_row(conn, queue.conversation_id).await?;
    }
    if reclaimed {
        queue
            .pause_reasons
            .0
            .retain(|reason| *reason != PauseReason::OwnerLost);
    }
    let mut slot = queue.slot()?;
    if matches!(
        to,
        ExecutionState::Stopped | ExecutionState::Failed | ExecutionState::OwnerLost
    ) {
        if let RunSlot::Running { input_id } = &slot {
            crate::inplace_jobs::wait::mark_handled_for_input_execution_in_tx(
                conn,
                queue.conversation_id,
                *input_id,
                execution_id,
                chrono::Utc::now(),
            )
            .await?;
        }
        crate::inplace_jobs::wait::mark_accepted_results_handled_in_tx(
            conn,
            queue.conversation_id,
            execution_id,
            chrono::Utc::now(),
        )
        .await?;
        crate::requests::close_for_ended_execution_in_tx(
            conn,
            queue.conversation_id,
            execution_id,
            if to == ExecutionState::OwnerLost {
                "owner_lost"
            } else {
                "execution_ended"
            },
            correlation_id,
        )
        .await?;
        let open: i64 = sqlx::query_scalar(crate::requests::LIVE_OPEN_REQUESTS)
            .bind(queue.conversation_id)
            .fetch_one(&mut *conn)
            .await?;
        if open == 0 {
            queue
                .hold_reasons
                .0
                .retain(|reason| *reason != HoldReason::AwaitingUserRequest);
        }
    }
    match to {
        ExecutionState::Running => queue.hold_reasons.0.retain(|reason| {
            !matches!(
                reason,
                HoldReason::ExecutionStarting | HoldReason::NoLiveExecution
            )
        }),
        ExecutionState::Stopped | ExecutionState::Failed => {
            if !retired
                && !matches!(
                    stored_outcome,
                    Some(
                        "user_stop"
                            | "start_cancelled"
                            | "force_stopped"
                            | "hibernated"
                            | "fork_failed"
                    )
                )
            {
                add_once(
                    &mut queue.pause_reasons.0,
                    if to == ExecutionState::Stopped {
                        PauseReason::ProcessExited
                    } else {
                        PauseReason::FatalError
                    },
                );
            }
            if !retired
                && to == ExecutionState::Failed
                && stored_outcome == Some("context_exhausted")
            {
                // Повторный отказ начинает заново: прежний ход сжатия к нему не относится.
                queue
                    .pause_reasons
                    .0
                    .retain(|reason| !matches!(reason, PauseReason::ContextExhausted { .. }));
                queue
                    .pause_reasons
                    .0
                    .push(PauseReason::ContextExhausted { compaction: None });
            }
            queue.hold_reasons.0.retain(|reason| {
                !matches!(
                    reason,
                    HoldReason::ExecutionStarting | HoldReason::RewindRetiring
                )
            });
            add_once(&mut queue.hold_reasons.0, HoldReason::NoLiveExecution);
            // Итога сжатия уже не будет: карточка не должна ждать его вечно.
            for reason in &mut queue.pause_reasons.0 {
                if let PauseReason::SessionStuck { compaction }
                | PauseReason::ContextExhausted { compaction } = reason
                    && *compaction == Some(CompactionProgress::Requested)
                {
                    *compaction = Some(CompactionProgress::Failed);
                }
            }
            crate::runs::close_open_in_tx(conn, execution_id).await?;
            // Открытая строка сжатия закрывается тем же переходом: иначе она идёт вечно.
            crate::compactions::close_open(
                conn,
                queue.conversation_id,
                execution_id,
                correlation_id,
            )
            .await?;
            if matches!(slot, RunSlot::Running { .. }) {
                slot = RunSlot::Free;
                queue
                    .hold_reasons
                    .0
                    .retain(|reason| *reason != HoldReason::RunInProgress);
            }
        }
        ExecutionState::OwnerLost => add_once(&mut queue.pause_reasons.0, PauseReason::OwnerLost),
        _ => {}
    }
    sqlx::query("update executions set state = $2, outcome = $3, phase = case when $2 in ('stopped', 'failed') then null else phase end, phase_at = case when $2 in ('stopped', 'failed') then null else phase_at end, phase_detail=case when $2 in ('stopped','failed') then null else phase_detail end, updated_at = now() where id = $1")
        .bind(execution_id)
        .bind(to.as_str())
        .bind(stored_outcome)
        .execute(&mut *conn)
        .await?;
    queue
        .save(conn, &slot, Some(execution_id), correlation_id)
        .await?;
    if let Some(machine_id) = start_receipt_machine {
        sqlx::query(
            "update commands
                set delivery_state = 'completed',
                    completed_at = coalesce(completed_at, now()),
                    result = '{\"started\":true}'
              where execution_id = $1 and machine_id = $2
                and kind in ('start_execution', 'go_start')
                and delivery_state <> 'completed'",
        )
        .bind(execution_id)
        .bind(machine_id)
        .execute(&mut *conn)
        .await?;
    }
    let (go_account, go_confirmed) =
        crate::go_named::account_confirmation_in_tx(&mut *conn, queue.conversation_id).await?;
    events::append(
        conn,
        state_event(
            queue.conversation_id,
            execution_id,
            generation,
            to,
            stored_outcome,
            correlation_id,
            go_account.map(|account| (account, go_confirmed)),
        ),
    )
    .await?;
    if matches!(to, ExecutionState::Stopped | ExecutionState::Failed) {
        crate::delivery::receipts::settle_steers_of_execution_in_tx(
            conn,
            execution_id,
            correlation_id,
        )
        .await?;
        crate::rewinds::on_execution_ended_in_tx(conn, execution_id, correlation_id).await?;
    }
    Ok(())
}

/// Состояние, в которое возвращается исполнение из `owner_lost`, пока владение доказуемо.
/// `None`, если вернуть нечего: исполнение не потеряно или журнал закрыт, то есть группа
/// завершилась. Без истории в событиях (срок хранения вышел) остаётся `running`.
pub async fn reclaim_target(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    execution_id: Uuid,
) -> Result<Option<ExecutionState>, sqlx::Error> {
    let lost: Option<bool> = sqlx::query_scalar(
        "select e.state = 'owner_lost'
                and not exists(select 1 from journal_cursors j
                               where j.execution_id = e.id and j.closed)
         from executions e where e.id = $1",
    )
    .bind(execution_id)
    .fetch_optional(&mut *conn)
    .await?;
    if lost != Some(true) {
        return Ok(None);
    }
    let previous: Option<String> = sqlx::query_scalar(
        "select payload->>'state' from events
         where scope = $1 and execution_id = $2 and kind = 'execution_state_changed'
           and payload->>'state' in ('created', 'starting', 'running', 'stopping')
         order by scope_seq desc limit 1",
    )
    .bind(
        Scope::Conversation {
            id: conversation_id,
        }
        .key(),
    )
    .bind(execution_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(Some(
        previous
            .and_then(|state| state.parse().ok())
            .unwrap_or(ExecutionState::Running),
    ))
}

pub async fn live(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<(Uuid, i64, ExecutionState)>, sqlx::Error> {
    let row: Option<(Uuid, i64, String)> = sqlx::query_as(
        "select id, generation, state from executions
         where conversation_id = $1 and state not in ('stopped', 'failed')",
    )
    .bind(conversation_id)
    .fetch_optional(conn)
    .await?;
    row.map(|(id, generation, state)| {
        state
            .parse()
            .map(|state| (id, generation, state))
            .map_err(|error| sqlx::Error::Decode(Box::new(error)))
    })
    .transpose()
}

/// Идёт ли ход: живой процесс, который ждёт ввода, никакой работы не ведёт.
pub async fn turn_in_progress(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(
           select 1 from executions e
           join queue_state q on q.conversation_id = e.conversation_id
           where e.conversation_id = $1
             and e.state not in ('stopped', 'failed', 'owner_lost')
             and (q.run_slot <> 'free'
                  or e.phase in ('generating', 'running_tool', 'context_maintenance',
                                 'awaiting_permission', 'awaiting_answer')
                  or exists(select 1 from requests r
                            where r.execution_id = e.id and r.state = 'open'
                              and r.kind not in ('spawn_approval', 'settings_change', 'cloud_window', 'release_change'))))",
    )
    .bind(conversation_id)
    .fetch_one(conn)
    .await
}

/// Исходы запуска, когда воркер не смог подготовить рабочую копию.
pub const WORKTREE_OUTCOMES: [&str; 3] = [
    "worktree_not_git",
    "worktree_base_unknown",
    "worktree_failed",
];

/// Воркер отказал запуску, которому нужна песочница Codex: команда ждала в очереди, пока она
/// была в отчёте машины, а к воркеру дошла уже без неё. Хаб сам отказывает так же
/// (`refuse_missing_sandbox`), поэтому исход носит то же имя.
pub const SANDBOX_OUTCOME: &str = "codex_sandbox_unavailable";

/// Форк родной сессии источника не создан: ветка окончательно отказала до передачи первого
/// ввода. Хаб повторяет её старт текстом.
pub const FORK_FAILED_OUTCOME: &str = "fork_failed";

/// Причина отказа воркера как исход исполнения: причины рабочей копии и песочницы Codex
/// владелец и родитель видят как есть, прочие сворачиваются в `start_rejected`.
pub fn start_rejected_outcome(reason: &str) -> &'static str {
    WORKTREE_OUTCOMES
        .into_iter()
        .chain([SANDBOX_OUTCOME])
        .find(|known| *known == reason)
        .unwrap_or("start_rejected")
}

fn legal_transition(from: ExecutionState, to: ExecutionState, outcome: Option<&str>) -> bool {
    use ExecutionState::*;
    matches!(
        (from, to, outcome),
        (Created, Created | Starting | OwnerLost, None)
            | (Created, Stopped, Some("start_cancelled"))
            | (Created, Failed, Some("start_rejected"))
            // Отказ форка приходит и на живом исполнении: ввод отклонён до передачи,
            // ветка перезапускается текстом.
            | (Created | Starting | Running, Failed, Some("fork_failed"))
            | (
                Created,
                Failed,
                Some(
                    "worktree_not_git"
                        | "worktree_base_unknown"
                        | "worktree_failed"
                        | "codex_sandbox_unavailable"
                )
            )
            | (Starting, Running | Stopping | OwnerLost, None)
            | (Running, Stopping | OwnerLost, None)
            | (Stopping, OwnerLost, None)
            | (
                OwnerLost,
                Created | Starting | Running | Stopping,
                Some(OWNER_RECLAIMED)
            )
            | (
                Created | Starting | Running | Stopping | OwnerLost,
                Stopped,
                Some("machine_rebooted")
            )
            | (
                Stopping,
                Stopped,
                Some(
                    "user_stop"
                        | "normal_exit"
                        | "start_cancelled"
                        | "force_stopped"
                        | "hibernated"
                        | "machine_shutdown",
                )
            )
            | (
                Stopping,
                Failed,
                Some(
                    "start_rejected"
                        | "worktree_not_git"
                        | "worktree_base_unknown"
                        | "worktree_failed"
                        | "fork_failed"
                        | "start_failed"
                        | "codex_state_backfill_stuck"
                        | "invalid_instructions"
                        | "cli_incompatible"
                        | "auth_required"
                        | "provider_go_access"
                        | "provider_region"
                        | "provider_account_disabled"
                        | "provider_billing"
                        | "crashed"
                        | "protocol_incompatible"
                        | "storage_failure"
                        | "supervisor_died"
                        | "context_exhausted"
                        | "admin_resolved"
                )
            )
            | (
                OwnerLost,
                Failed,
                Some("supervisor_died" | "admin_resolved")
            )
    )
}

fn add_once<T: PartialEq>(reasons: &mut Vec<T>, reason: T) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

fn state_event(
    conversation_id: Uuid,
    execution_id: Uuid,
    generation: i64,
    state: ExecutionState,
    outcome: Option<&str>,
    correlation_id: Uuid,
    go: Option<(String, bool)>,
) -> NewEvent {
    let mut payload = json!({"state": state, "generation": generation, "outcome": outcome});
    if let Some((account, confirmed)) = go {
        payload["go_account"] = json!(account);
        payload["go_confirmed"] = json!(confirmed);
    }
    NewEvent {
        scope: Scope::Conversation {
            id: conversation_id,
        },
        kind: "execution_state_changed",
        conversation_id: Some(conversation_id),
        execution_id: Some(execution_id),
        payload,
        correlation_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stuck_codex_state_backfill_is_a_legal_start_failure() {
        assert!(legal_transition(
            ExecutionState::Stopping,
            ExecutionState::Failed,
            Some("codex_state_backfill_stuck"),
        ));
    }

    #[test]
    fn an_inactive_go_subscription_stops_the_execution_with_its_own_outcome() {
        assert!(legal_transition(
            ExecutionState::Stopping,
            ExecutionState::Failed,
            Some("provider_go_access"),
        ));
    }

    #[test]
    fn a_region_refusal_stops_the_execution_with_its_own_outcome() {
        assert!(legal_transition(
            ExecutionState::Stopping,
            ExecutionState::Failed,
            Some("provider_region"),
        ));
    }

    #[test]
    fn provider_account_refusals_stop_the_execution_with_their_own_outcome() {
        for outcome in ["provider_account_disabled", "provider_billing"] {
            assert!(
                legal_transition(
                    ExecutionState::Stopping,
                    ExecutionState::Failed,
                    Some(outcome),
                ),
                "{outcome}"
            );
        }
    }
}
