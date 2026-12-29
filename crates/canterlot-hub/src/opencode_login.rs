//! Вход OpenCode из приложения: одна попытка на машину, её срок и состояние, эпизоды
//! потерянного входа и продолжение упавших сессий после удачного входа.
//!
//! Ссылка и код живут только в попытке и в её событиях: после конца попытки хаб стирает
//! их и из строки, и из уже записанных событий. Воркер присылает состояния по потоку
//! управления, хаб проверяет адрес ещё раз и хранит последнее состояние.

use axum::http::Uri;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    events::{self, NewEvent, Scope},
    session::Registry,
};

/// Харнесс, к которому относится вход: интеграция у OpenCode одна.
pub const HARNESS: &str = "opencode";
/// Сколько живёт попытка, если OpenCode не назвал свой срок.
const ATTEMPT_LIFETIME: TimeDelta = TimeDelta::minutes(10);
/// Потолок возраста эпизода потери входа.
pub const EPISODE_MAX_AGE: TimeDelta = TimeDelta::days(7);
/// Промежуток между продолжениями: каждая сессия просыпается своей транзакцией.
const RESUME_GAP_SECONDS: i64 = 5;
/// Закрытый набор причин отказа: воркер присылает только их.
pub const FAIL_REASONS: [&str; 6] = [
    "not_ready",
    "unexpected_flow",
    "denied",
    "expired",
    "server_error",
    "cancelled",
];
const STATES: [&str; 5] = ["pending", "complete", "failed", "expired", "cancelled"];
/// Отказы хода, после которых вход считался потерянным: `provider.auth` OpenCode и
/// подпись самого воркера.
const AUTH_CATEGORIES: [&str; 2] = ["authentication_failed", "auth_required"];

/// Состояние попытки для карточки машины и листа входа.
#[derive(Clone, Debug, Default, Deserialize, Serialize, ToSchema)]
pub struct LoginView {
    /// Живой воркер умеет вход из приложения.
    pub supported: bool,
    /// `machine_unavailable` или `capability_missing`; `null` — вход доступен.
    pub unavailable_reason: Option<String>,
    /// `pending`, `complete`, `failed`, `expired` или `cancelled`; `null` — попыток не было.
    pub state: Option<String>,
    /// Только у `pending`: ссылка на страницу входа OpenCode.
    pub url: Option<String>,
    /// Только у `pending`: код со страницы, если он есть в ссылке.
    pub user_code: Option<String>,
    /// Только у `pending`: срок попытки.
    pub expires_at: Option<String>,
    /// Только у `complete`: подпись подключения, к которому привязана машина.
    pub account_label: Option<String>,
    /// Причина отказа: закрытый набор.
    pub reason: Option<String>,
    /// Переключатель «Продолжить упавшие сессии»; по умолчанию включён.
    pub resume: bool,
    /// Сколько сессий этой машины и харнесса упало на входе и ждёт продолжения.
    pub resumable_count: u64,
}

#[derive(sqlx::FromRow)]
struct AttemptRow {
    request_id: Uuid,
    state: String,
    url: Option<String>,
    user_code: Option<String>,
    expires_at: Option<DateTime<Utc>>,
    account_label: Option<String>,
    reason: Option<String>,
    resume: bool,
    resume_scheduled: bool,
    ended_at: Option<DateTime<Utc>>,
}

fn wire(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn optional(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

fn bounded(value: &str, max: usize) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control())
        .take(max)
        .collect()
}

/// `https` на `opencode.ai` или поддомене, без учётных данных в адресе. Ту же проверку
/// делает воркер; хаб повторяет её, потому что адрес пришёл по сети.
pub fn login_url_allowed(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 2048 {
        return false;
    }
    let Ok(uri) = raw.parse::<Uri>() else {
        return false;
    };
    if uri.scheme_str() != Some("https") {
        return false;
    }
    let Some(authority) = uri.authority() else {
        return false;
    };
    if authority.as_str().contains('@') {
        return false;
    }
    let host = authority.host().to_ascii_lowercase();
    host == "opencode.ai" || host.ends_with(".opencode.ai")
}

fn valid_state(state: &str) -> bool {
    STATES.contains(&state)
}

fn terminal(state: &str) -> bool {
    state != "pending"
}

async fn attempt(
    conn: &mut PgConnection,
    machine: Uuid,
) -> Result<Option<AttemptRow>, sqlx::Error> {
    sqlx::query_as::<_, AttemptRow>(
        "select request_id,state,url,user_code,expires_at,account_label,reason,resume,resume_scheduled,
           ended_at
           from machine_login_attempts where machine_id=$1",
    )
    .bind(machine)
    .fetch_optional(&mut *conn)
    .await
}

fn view_of(row: &AttemptRow, now: DateTime<Utc>) -> LoginView {
    let pending = row.state == "pending" && row.expires_at.is_none_or(|at| at > now);
    LoginView {
        supported: true,
        unavailable_reason: None,
        state: Some(row.state.clone()),
        url: pending.then(|| row.url.clone()).flatten(),
        user_code: pending.then(|| row.user_code.clone()).flatten(),
        expires_at: pending.then(|| row.expires_at.map(wire)).flatten(),
        account_label: row.account_label.clone(),
        reason: row.reason.clone(),
        resume: row.resume,
        resumable_count: 0,
    }
}

/// Текущее состояние попытки и число сессий, которые можно продолжить. Просроченная
/// попытка становится `expired` по часам хаба прямо при чтении.
pub async fn view(
    pool: &PgPool,
    machine: Uuid,
    now: DateTime<Utc>,
) -> Result<LoginView, sqlx::Error> {
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            owner_of(conn, machine).await?;
            expire_in_tx(conn, machine, now).await?;
            let mut view = match attempt(conn, machine).await? {
                Some(row) => view_of(&row, now),
                None => LoginView {
                    supported: true,
                    resume: true,
                    ..Default::default()
                },
            };
            view.resumable_count = resumable_count_in_tx(conn, machine, now).await?;
            Ok(view)
        })
    })
    .await
}

async fn owner_of(conn: &mut PgConnection, machine: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
    // Блокировка строки машины сериализует все обращения к попытке входа, даже когда
    // самой строки попытки ещё нет: иначе два одновременных POST вставили бы две.
    sqlx::query_scalar("select owner_id from machines where id=$1 for update")
        .bind(machine)
        .fetch_optional(&mut *conn)
        .await
}

/// Поля события о состоянии входа: ссылка и код живут только до конца попытки.
struct LoginEvent<'a> {
    state: &'a str,
    url: Option<&'a str>,
    user_code: Option<&'a str>,
    expires_at: Option<DateTime<Utc>>,
    account_label: Option<&'a str>,
    reason: Option<&'a str>,
}

async fn emit(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
    event: LoginEvent<'_>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let mut payload = json!({
        "machine_id": machine,
        "state": event.state,
        "url": event.url,
        "user_code": event.user_code,
        "expires_at": event.expires_at.map(wire),
        "account_label": event.account_label,
        "reason": event.reason,
    });
    if let Some(object) = payload.as_object_mut() {
        // Ключи без значения остаются в событии явно: клиент не отличает «нет поля» от
        // «стёрто после конца попытки».
        for key in ["url", "user_code", "expires_at", "account_label", "reason"] {
            object.entry(key.to_owned()).or_insert(Value::Null);
        }
    }
    events::append(
        conn,
        NewEvent {
            scope: Scope::Machines { owner_id: owner },
            kind: "harness_login_changed",
            conversation_id: None,
            execution_id: None,
            payload,
            correlation_id,
        },
    )
    .await?;
    Ok(())
}

/// После конца попытки ссылка и код стираются и из строки, и из уже записанных событий:
/// перезагрузка листа не должна показать код прошедшего входа.
pub(crate) async fn scrub_events(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update events set payload=payload||jsonb_build_object('url',null,'user_code',null)
          where scope=$1 and kind='harness_login_changed'
            and payload->>'machine_id'=$2",
    )
    .bind(Scope::Machines { owner_id: owner }.key())
    .bind(machine.to_string())
    .execute(conn)
    .await?;
    Ok(())
}

/// Конец попытки по часам хаба.
async fn expire_in_tx(
    conn: &mut PgConnection,
    machine: Uuid,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let Some(owner) = owner_of(&mut *conn, machine).await? else {
        return Ok(false);
    };
    let due: Option<(String, Option<DateTime<Utc>>)> = sqlx::query_as(
        "select state,expires_at from machine_login_attempts
          where machine_id=$1 for update",
    )
    .bind(machine)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((state, expires_at)) = due else {
        return Ok(false);
    };
    if state != "pending" || expires_at.is_none_or(|at| at > now) {
        return Ok(false);
    }
    sqlx::query(
        "update machine_login_attempts set state='expired',url=null,user_code=null,
           reason='expired',ended_at=$2,updated_at=clock_timestamp()
         where machine_id=$1",
    )
    .bind(machine)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    scrub_events(&mut *conn, owner, machine).await?;
    emit(
        &mut *conn,
        owner,
        machine,
        LoginEvent {
            state: "expired",
            url: None,
            user_code: None,
            expires_at: None,
            account_label: None,
            reason: Some("expired"),
        },
        Uuid::now_v7(),
    )
    .await?;
    Ok(true)
}

/// Машина ушла: идущая попытка не переживёт её сеанс.
async fn fail_offline_in_tx(
    conn: &mut PgConnection,
    machine: Uuid,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let Some(owner) = owner_of(&mut *conn, machine).await? else {
        return Ok(false);
    };
    let state: Option<String> = sqlx::query_scalar(
        "select state from machine_login_attempts where machine_id=$1 for update",
    )
    .bind(machine)
    .fetch_optional(&mut *conn)
    .await?;
    if state.as_deref() != Some("pending") {
        return Ok(false);
    }
    sqlx::query(
        "update machine_login_attempts set state='failed',url=null,user_code=null,
           reason='machine_offline',ended_at=$2,updated_at=clock_timestamp()
         where machine_id=$1",
    )
    .bind(machine)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    scrub_events(&mut *conn, owner, machine).await?;
    emit(
        &mut *conn,
        owner,
        machine,
        LoginEvent {
            state: "failed",
            url: None,
            user_code: None,
            expires_at: None,
            account_label: None,
            reason: Some("machine_offline"),
        },
        Uuid::now_v7(),
    )
    .await?;
    Ok(true)
}

/// Периодическая уборка: срок попытки и потолок возраста эпизода. Отдельная задача,
/// потому что срок наступает без запроса владельца.
pub async fn expire_due(pool: &PgPool, registry: &Registry, now: DateTime<Utc>) {
    let machines: Vec<(Uuid,)> = match sqlx::query_as(
        "select machine_id from machine_login_attempts where state='pending'",
    )
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(kind = "opencode_login_database", error = %crate::dberr::describe(&error), "login expiry read failed");
            return;
        }
    };
    for (machine,) in machines {
        if registry.session_info(machine).is_none() {
            match crate::db::in_tx(pool, move |conn| {
                Box::pin(async move { fail_offline_in_tx(conn, machine, now).await })
            })
            .await
            {
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(kind = "opencode_login_database", error = %crate::dberr::describe(&error), "login offline marking failed")
                }
            }
        } else {
            match crate::db::in_tx(pool, move |conn| {
                Box::pin(async move { expire_in_tx(conn, machine, now).await })
            })
            .await
            {
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(kind = "opencode_login_database", error = %crate::dberr::describe(&error), "login expiry failed")
                }
            }
        }
    }
}

/// Машина ушла между стартом попытки и отправкой запроса: попытка не переживёт её сеанс.
pub async fn mark_offline(
    pool: &PgPool,
    machine: Uuid,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move { fail_offline_in_tx(conn, machine, now).await })
    })
    .await
}

/// Эпизод старше семи дней закрывается сам: пуш и продолжение к нему больше не относятся.
/// Пометка воркера при этом не трогается — `auth` харнесса остаётся `required`.
pub async fn close_aged_episodes(pool: &PgPool, now: DateTime<Utc>) -> Result<u64, sqlx::Error> {
    let closed = sqlx::query(
        "update harness_auth_episodes set closed_at=opened_at+$2
          where closed_at is null and opened_at+$2 <= $1",
    )
    .bind(now)
    .bind(EPISODE_MAX_AGE)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(closed)
}

/// Фоновая уборка попыток и эпизодов.
pub async fn run(pool: PgPool, registry: Registry, shutdown: tokio::sync::watch::Receiver<bool>) {
    crate::singleton::local(&pool, "opencode_login", shutdown.clone(), |_| async {
        let mut shutdown = shutdown.clone();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(15));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let now = Utc::now();
                    expire_due(&pool, &registry, now).await;
                    if let Err(error) = close_aged_episodes(&pool, now).await {
                        tracing::warn!(kind = "opencode_login_database", error = %crate::dberr::describe(&error), "auth episode age close failed");
                    }
                }
                _ = crate::dispatcher::wait_for_shutdown(&mut shutdown) => return,
            }
        }
    }).await;
}

/// Начать попытку или вернуть текущую. Возвращает `request_id`, если воркеру надо
/// послать новый запрос. После удачного входа попытка остаётся `complete`, пока харнесс
/// не потеряет вход снова: новая пометка `auth: required` или открытый после этого
/// эпизод начинают новую попытку.
pub async fn start_or_current(
    pool: &PgPool,
    machine: Uuid,
    now: DateTime<Utc>,
) -> Result<(LoginView, Option<Uuid>), sqlx::Error> {
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            let owner = owner_of(conn, machine)
                .await?
                .ok_or(sqlx::Error::RowNotFound)?;
            let mut row = attempt(conn, machine).await?;
            // Просроченная попытка не возвращается как идущая: сначала её конец.
            if let Some(current) = &row
                && current.state == "pending"
                && current.expires_at.is_none_or(|at| at <= now)
            {
                expire_in_tx(conn, machine, now).await?;
                row = attempt(conn, machine).await?;
            }
            let start = match &row {
                None => true,
                Some(current) if current.state == "pending" => false,
                Some(current) if current.state == "complete" => {
                    start_after_complete_in_tx(conn, machine, current.ended_at).await?
                }
                Some(_) => true,
            };
            // Выбор владельца переживает новую попытку: он про сессии, а не про вход.
            let resume = row.as_ref().is_none_or(|current| current.resume);
            let mut request = None;
            if start {
                let request_id = Uuid::now_v7();
                let expires_at = now + ATTEMPT_LIFETIME;
                sqlx::query(
                    "insert into machine_login_attempts(machine_id,request_id,state,expires_at,resume,
                       started_at,ended_at,updated_at)
                     values($1,$2,'pending',$3,$4,$5,null,clock_timestamp())
                     on conflict(machine_id) do update set
                       request_id=excluded.request_id,state='pending',url=null,user_code=null,
                       expires_at=excluded.expires_at,account_label=null,reason=null,
                       resume=excluded.resume,resume_scheduled=false,
                       started_at=excluded.started_at,ended_at=null,updated_at=clock_timestamp()",
                )
                .bind(machine)
                .bind(request_id)
                .bind(expires_at)
                .bind(resume)
                .bind(now)
                .execute(&mut *conn)
                .await?;
                row = attempt(conn, machine).await?;
                emit(
                    conn,
                    owner,
                    machine,
                    LoginEvent {
                        state: "pending",
                        url: None,
                        user_code: None,
                        expires_at: Some(expires_at),
                        account_label: None,
                        reason: None,
                    },
                    Uuid::now_v7(),
                )
                .await?;
                request = Some(request_id);
            }
            let mut view = match &row {
                Some(current) => view_of(current, now),
                None => LoginView {
                    supported: true,
                    resume,
                    ..Default::default()
                },
            };
            view.resumable_count = resumable_count_in_tx(conn, machine, now).await?;
            Ok((view, request))
        })
    })
    .await
}

/// Вход после удачного завершения потерян снова: харнесс помечен `auth: required` или
/// последний `complete` старше открытого эпизода.
async fn start_after_complete_in_tx(
    conn: &mut PgConnection,
    machine: Uuid,
    ended_at: Option<DateTime<Utc>>,
) -> Result<bool, sqlx::Error> {
    let marked: bool = sqlx::query_scalar(
        "select exists(select 1 from machine_harnesses
          where machine_id=$1 and harness=$2
            and jsonb_typeof(auth_required)='array'
            and jsonb_array_length(auth_required)>0)",
    )
    .bind(machine)
    .bind(HARNESS)
    .fetch_one(&mut *conn)
    .await?;
    if marked {
        return Ok(true);
    }
    let opened: Option<DateTime<Utc>> = sqlx::query_scalar(
        "select min(opened_at) from harness_auth_episodes
          where machine_id=$1 and harness=$2 and closed_at is null",
    )
    .bind(machine)
    .bind(HARNESS)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    Ok(opened.is_some_and(|opened| ended_at.is_none_or(|ended| ended < opened)))
}

/// Переключатель «Продолжить упавшие сессии» — отдельный вызов: POST только начинает вход.
/// Включая его после `complete`, хаб сразу ставит продолжение; выключая, снимает ещё
/// не сработавшие задания.
pub async fn set_resume(
    pool: &PgPool,
    machine: Uuid,
    resume: bool,
    now: DateTime<Utc>,
) -> Result<LoginView, sqlx::Error> {
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            owner_of(conn, machine)
                .await?
                .ok_or(sqlx::Error::RowNotFound)?;
            expire_in_tx(conn, machine, now).await?;
            let row = attempt(conn, machine).await?;
            let Some(current) = row else {
                return Ok(LoginView {
                    supported: true,
                    resume,
                    ..Default::default()
                });
            };
            sqlx::query(
                "update machine_login_attempts set resume=$2,updated_at=clock_timestamp()
                 where machine_id=$1",
            )
            .bind(machine)
            .bind(resume)
            .execute(&mut *conn)
            .await?;
            if resume {
                if current.state == "complete" && !current.resume_scheduled {
                    let queued = schedule_resume_in_tx(conn, machine, now).await?;
                    sqlx::query(
                        "update machine_login_attempts set resume_scheduled=true,
                           updated_at=clock_timestamp() where machine_id=$1",
                    )
                    .bind(machine)
                    .execute(&mut *conn)
                    .await?;
                    tracing::info!(
                        kind = "opencode_login_resume",
                        machine_id = %machine,
                        queued,
                        "login continuation scheduled"
                    );
                }
            } else {
                // Задания ещё не сработали: выключенный переключатель должен остановить и их.
                sqlx::query(
                    "delete from scheduled_jobs
                      where kind='session_task' and state='pending'
                        and payload->>'action'='login_resume'
                        and conversation_id in
                            (select id from conversations where machine_id=$1)",
                )
                .bind(machine)
                .execute(&mut *conn)
                .await?;
                // Включение после выключения снова поставит продолжение.
                sqlx::query(
                    "update machine_login_attempts set resume_scheduled=false,
                       updated_at=clock_timestamp() where machine_id=$1",
                )
                .bind(machine)
                .execute(&mut *conn)
                .await?;
            }
            let row = attempt(conn, machine).await?;
            let mut view = match &row {
                Some(current) => view_of(current, now),
                None => LoginView {
                    supported: true,
                    resume,
                    ..Default::default()
                },
            };
            view.resumable_count = resumable_count_in_tx(conn, machine, now).await?;
            Ok(view)
        })
    })
    .await
}

/// Отмена: воркер получает запрос и сообщает исход сам. Нет попытки — отменять нечего.
pub async fn cancel(
    pool: &PgPool,
    machine: Uuid,
    now: DateTime<Utc>,
) -> Result<(LoginView, Option<Uuid>), sqlx::Error> {
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            owner_of(conn, machine).await?;
            expire_in_tx(conn, machine, now).await?;
            let row = attempt(conn, machine).await?;
            let request = row
                .as_ref()
                .and_then(|current| (current.state == "pending").then_some(current.request_id));
            let mut view = match &row {
                Some(current) => view_of(current, now),
                None => LoginView {
                    supported: true,
                    resume: true,
                    ..Default::default()
                },
            };
            view.resumable_count = resumable_count_in_tx(conn, machine, now).await?;
            Ok((view, request))
        })
    })
    .await
}

/// Состояние от воркера. Запоздавшее и чужое состояние (другой `request_id`) отбрасывается.
pub async fn apply_state(
    pool: &PgPool,
    machine: Uuid,
    reply: &canterlot_proto::worker::v1::OpenCodeLoginState,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let Ok(request_id) = Uuid::parse_str(&reply.request_id) else {
        return Ok(());
    };
    if !valid_state(reply.state.as_str()) {
        return Ok(());
    }
    let reply = reply.clone();
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move {
            let state = reply.state.as_str();
            let Some(owner) = owner_of(conn, machine).await? else {
                return Ok(());
            };
            let Some(current) = attempt(conn, machine).await? else {
                return Ok(());
            };
            if current.request_id != request_id || terminal(&current.state) {
                return Ok(());
            }
            if state == "pending" {
                let raw_url = reply.url.as_str();
                let (url, code, reason) = if raw_url.is_empty() {
                    (None, None, None)
                } else if login_url_allowed(raw_url) {
                    (
                        Some(bounded(raw_url, 2048)),
                        optional(&bounded(&reply.user_code, 64)),
                        None,
                    )
                } else {
                    // Адрес проверяется ещё раз на хабе: воркер мог быть старым или сломанным.
                    (None, None, Some("unexpected_flow"))
                };
                let expires_at = if reply.expires_at_ms == 0 {
                    current.expires_at.or(Some(now + ATTEMPT_LIFETIME))
                } else {
                    DateTime::from_timestamp_millis(
                        i64::try_from(reply.expires_at_ms).unwrap_or(i64::MAX),
                    )
                    .map(|at| at.with_timezone(&Utc))
                    .or(current.expires_at)
                };
                if let Some(reason) = reason {
                    fail_in_tx(conn, owner, machine, reason, now, Uuid::now_v7()).await?;
                    return Ok(());
                }
                let changed = url != current.url
                    || code != current.user_code
                    || expires_at != current.expires_at
                    || current.state != "pending";
                sqlx::query(
                    "update machine_login_attempts set state='pending',url=$2,user_code=$3,
                       expires_at=$4,reason=null,updated_at=clock_timestamp()
                     where machine_id=$1",
                )
                .bind(machine)
                .bind(&url)
                .bind(&code)
                .bind(expires_at)
                .execute(&mut *conn)
                .await?;
                if changed {
                    emit(
                        conn,
                        owner,
                        machine,
                        LoginEvent {
                            state: "pending",
                            url: url.as_deref(),
                            user_code: code.as_deref(),
                            expires_at,
                            account_label: None,
                            reason: None,
                        },
                        Uuid::now_v7(),
                    )
                    .await?;
                }
                return Ok(());
            }
            if state == "complete" {
                let label = optional(&bounded(&reply.account_label, 200));
                sqlx::query(
                    "update machine_login_attempts set state='complete',url=null,user_code=null,
                       account_label=$2,reason=null,ended_at=$3,updated_at=clock_timestamp()
                     where machine_id=$1",
                )
                .bind(machine)
                .bind(&label)
                .bind(now)
                .execute(&mut *conn)
                .await?;
                scrub_events(conn, owner, machine).await?;
                emit(
                    conn,
                    owner,
                    machine,
                    LoginEvent {
                        state: "complete",
                        url: None,
                        user_code: None,
                        expires_at: None,
                        account_label: label.as_deref(),
                        reason: None,
                    },
                    Uuid::now_v7(),
                )
                .await?;
                // Продолжение — только по решению владельца: переключатель по умолчанию включён.
                let (resume, scheduled): (bool, bool) = sqlx::query_as(
                    "select resume,resume_scheduled from machine_login_attempts where machine_id=$1",
                )
                .bind(machine)
                .fetch_one(&mut *conn)
                .await?;
                if resume && !scheduled {
                    let queued = schedule_resume_in_tx(conn, machine, now).await?;
                    sqlx::query(
                        "update machine_login_attempts set resume_scheduled=true,
                           updated_at=clock_timestamp() where machine_id=$1",
                    )
                    .bind(machine)
                    .execute(&mut *conn)
                    .await?;
                    tracing::info!(
                        kind = "opencode_login_resume",
                        machine_id = %machine,
                        queued,
                        "login continuation scheduled"
                    );
                }
                return Ok(());
            }
            // `failed`, `expired` и `cancelled`: воркер назвал причину, хаб сводит её к набору.
            let reason = match state {
                "cancelled" => "cancelled",
                "expired" => "expired",
                _ => {
                    if FAIL_REASONS.contains(&reply.reason.as_str()) {
                        reply.reason.as_str()
                    } else {
                        "server_error"
                    }
                }
            };
            fail_in_tx(conn, owner, machine, reason, now, Uuid::now_v7()).await
        })
    })
    .await
}

async fn fail_in_tx(
    conn: &mut PgConnection,
    owner: Uuid,
    machine: Uuid,
    reason: &str,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let state = if reason == "expired" {
        "expired"
    } else if reason == "cancelled" {
        "cancelled"
    } else {
        "failed"
    };
    sqlx::query(
        "update machine_login_attempts set state=$2,url=null,user_code=null,reason=$3,
           ended_at=$4,updated_at=clock_timestamp() where machine_id=$1",
    )
    .bind(machine)
    .bind(state)
    .bind(reason)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    scrub_events(&mut *conn, owner, machine).await?;
    emit(
        conn,
        owner,
        machine,
        LoginEvent {
            state,
            url: None,
            user_code: None,
            expires_at: None,
            account_label: None,
            reason: Some(reason),
        },
        correlation_id,
    )
    .await
}

/// Сессии машины и харнесса, чей последний ход упал на входе после прошлого эпизода и
/// которые с тех пор никто не трогал.
fn candidates_sql() -> &'static str {
    "with bounds as (
       select coalesce(max(closed_at), $3::timestamptz) as since
         from harness_auth_episodes where machine_id=$1 and harness=$2
     ), latest as (
       select c.id conversation_id,r.input_command_id,r.finished_at,r.error_category,
              r.outcome,e.model_requested,i.input_seq,e.id execution_id,
              row_number() over (partition by c.id order by r.started_at desc) rn
         from conversations c
         join queue_state q on q.conversation_id=c.id
         join runs r on r.conversation_id=c.id
         join executions e on e.id=r.execution_id
         join inputs i on i.command_id=r.input_command_id and i.conversation_id=c.id
        where c.machine_id=$1 and c.harness=$2 and not q.journal_fatal_pause
          and c.trashed_at is null and c.archived_at is null and c.accepted_at is null
          and c.side_of is null
     )
     select latest.conversation_id,latest.input_command_id,
            (select r2.finish_count from runs r2 where r2.input_command_id=latest.input_command_id) finish_count,
            latest.finished_at,latest.error_category
       from latest,bounds
      where latest.rn=1
        and latest.finished_at is not null
        -- Продолжается только упавший ход OpenCode: удачный и прерванный не трогаются,
        -- а отказ входа другого провайдера к потерянному входу OpenCode не относится.
        and latest.outcome='failed'
        and split_part(coalesce(latest.model_requested,''),'/',1) in ('opencode','opencode-go')
        and latest.finished_at > greatest(bounds.since,$4::timestamptz)
        and (
          latest.error_category = any($5)
          or (latest.error_category is null
              and exists(select 1 from harness_auth_episodes ep
                          where ep.machine_id=$1 and ep.harness=$2
                            and ep.opened_at >= bounds.since))
        )
        and not exists(select 1 from inputs n where n.conversation_id=latest.conversation_id
                         and n.input_seq>latest.input_seq and not n.service_note)
        and not exists(select 1 from executions x where x.id=latest.execution_id
                         and (x.owner_stop_requested
                              or coalesce(x.owner_stop_input_seq,0)>=latest.input_seq))
        and not exists(select 1 from executions x2 where x2.conversation_id=latest.conversation_id
                         and x2.id<>latest.execution_id
                         and x2.created_at>(select r3.started_at from runs r3
                                            where r3.input_command_id=latest.input_command_id))"
}

/// Вход провайдера модели потерян по пометке воркера: старт такой сессии отказывает.
/// Пометка живёт на харнессе, а провайдер берётся из идентификатора модели.
pub async fn model_auth_required(
    pool: &PgPool,
    machine: Uuid,
    harness: &str,
    model: &str,
) -> Result<bool, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    model_auth_required_in_tx(&mut conn, machine, harness, model).await
}

/// То же под уже взятой транзакцией: старт проверяет пометку входа на сериализованной
/// границе, а не только в HTTP перед ней.
pub async fn model_auth_required_in_tx(
    conn: &mut sqlx::PgConnection,
    machine: Uuid,
    harness: &str,
    model: &str,
) -> Result<bool, sqlx::Error> {
    let marks: Option<Value> = sqlx::query_scalar(
        "select auth_required from machine_harnesses where machine_id=$1 and harness=$2",
    )
    .bind(machine)
    .bind(harness)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(marks) = marks else {
        return Ok(false);
    };
    let provider = model
        .split_once('/')
        .map(|(provider, _)| provider)
        .or_else(|| canterlot_proto::harness::provider_of(harness));
    Ok(provider.is_some_and(|provider| {
        marks.as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item["provider"].as_str() == Some(provider))
        })
    }))
}

/// Модель принадлежит провайдерам, чей вход OpenCode общий: `opencode` и `opencode-go`.
pub fn lost_login_provider(model: Option<&str>) -> bool {
    model
        .and_then(|model| model.split_once('/'))
        .is_some_and(|(provider, _)| matches!(provider, "opencode" | "opencode-go"))
}

/// Строка кандидата: разговор, ввод упавшего хода, номер конца, время и категория.
type CandidateRow = (Uuid, Uuid, i32, DateTime<Utc>, Option<String>);

async fn candidates(
    conn: &mut PgConnection,
    machine: Uuid,
    now: DateTime<Utc>,
) -> Result<Vec<(Uuid, Uuid, i32)>, sqlx::Error> {
    let rows: Vec<CandidateRow> = sqlx::query_as(candidates_sql())
        .bind(machine)
        .bind(HARNESS)
        .bind(now - EPISODE_MAX_AGE)
        .bind(now - EPISODE_MAX_AGE)
        .bind(&AUTH_CATEGORIES[..])
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(conversation, command, finish, _, _)| (conversation, command, finish))
        .collect())
}

/// Сколько сессий ждёт продолжения после входа.
pub async fn resumable_count(
    pool: &PgPool,
    machine: Uuid,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    crate::db::in_tx(pool, move |conn| {
        Box::pin(async move { resumable_count_in_tx(conn, machine, now).await })
    })
    .await
}

async fn resumable_count_in_tx(
    conn: &mut PgConnection,
    machine: Uuid,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    Ok(candidates(conn, machine, now).await?.len() as u64)
}

/// Ставит продолжение каждой упавшей сессии своим заданием с промежутком: каждая
/// сработает в своей транзакции, а гонку с ручным продолжением разрешит проверка задания.
pub async fn schedule_resume_in_tx(
    conn: &mut PgConnection,
    machine: Uuid,
    now: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    let owner = owner_of(&mut *conn, machine)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
    let candidates = candidates(&mut *conn, machine, now).await?;
    let mut queued = 0;
    for (index, (conversation, command, finish)) in candidates.into_iter().enumerate() {
        let due = now + TimeDelta::seconds(RESUME_GAP_SECONDS * index as i64);
        let payload = json!({
            "action": "login_resume",
            "trigger_run_id": command,
            "finish": finish.to_string(),
            "category": "login",
        });
        let inserted = sqlx::query(
            "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
             values($1,'session_task',$2,$3,$4,$5)
             on conflict ((payload->>'trigger_run_id'),(payload->>'finish'))
               where kind='session_task' and payload->>'action'='login_resume'
             do nothing",
        )
        .bind(Uuid::now_v7())
        .bind(owner)
        .bind(conversation)
        .bind(due)
        .bind(&payload)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        queued += inserted;
    }
    Ok(queued)
}

/// Открыть эпизод потерянного входа по новой пометке воркера и поставить пуш.
pub async fn open_episode_in_tx(
    conn: &mut PgConnection,
    machine: Uuid,
    harness: &str,
    integration: &str,
    provider: &str,
    reason: &str,
    now: DateTime<Utc>,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into harness_auth_episodes(id,machine_id,harness,integration,provider,opened_at,reason)
         values($1,$2,$3,$4,$5,$6,$7)
         on conflict (machine_id,harness,integration) where closed_at is null do nothing",
    )
    .bind(id)
    .bind(machine)
    .bind(harness)
    .bind(integration)
    .bind(provider)
    .bind(now)
    .bind(reason)
    .execute(&mut *conn)
    .await?;
    let id: Uuid = sqlx::query_scalar(
        "select id from harness_auth_episodes
          where machine_id=$1 and harness=$2 and integration=$3 and closed_at is null",
    )
    .bind(machine)
    .bind(harness)
    .bind(integration)
    .fetch_one(&mut *conn)
    .await?;
    if crate::notify::credential_auth_required_in_tx(
        &mut *conn,
        machine,
        harness,
        provider,
        Some(id),
    )
    .await?
    {
        sqlx::query("update harness_auth_episodes set pushed_at=clock_timestamp() where id=$1")
            .bind(id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(id)
}

/// Пометка снята: эпизод закрывается, новый откроется только после новой пометки.
pub async fn close_episode_in_tx(
    conn: &mut PgConnection,
    machine: Uuid,
    harness: &str,
    integration: &str,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let closed = sqlx::query(
        "update harness_auth_episodes set closed_at=$4
          where machine_id=$1 and harness=$2 and integration=$3 and closed_at is null",
    )
    .bind(machine)
    .bind(harness)
    .bind(integration)
    .bind(now)
    .execute(conn)
    .await?
    .rows_affected();
    Ok(closed > 0)
}

/// Пуш, ещё не ушедший для открытого эпизода (например, пуши были выключены при открытии).
pub async fn push_pending_episodes_in_tx(
    conn: &mut PgConnection,
    machine: Uuid,
) -> Result<(), sqlx::Error> {
    let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
        "select id,harness,provider from harness_auth_episodes
          where machine_id=$1 and closed_at is null and pushed_at is null",
    )
    .bind(machine)
    .fetch_all(&mut *conn)
    .await?;
    for (id, harness, provider) in rows {
        let provider = if provider.is_empty() {
            HARNESS
        } else {
            provider.as_str()
        };
        if crate::notify::credential_auth_required_in_tx(
            &mut *conn,
            machine,
            &harness,
            provider,
            Some(id),
        )
        .await?
        {
            sqlx::query("update harness_auth_episodes set pushed_at=clock_timestamp() where id=$1")
                .bind(id)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}
