//! Задание `session_task`: в его транзакции живёт только очередь адресата, поэтому
//! две очереди вместе никогда не блокируются.

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::{
    config::LimitsConfig,
    crunch::JobOutcome,
    delivery::{ContentBlock, SubmitError, SubmitInput, submit_input_in_tx},
    scheduler::ClaimedJob,
    session::Registry,
    session_tools::{accept, origin, send, settle::IDLE_BACKGROUND, spawn, summary},
};

#[derive(Deserialize)]
struct EventJob {
    target_id: Uuid,
    state: String,
    chain_depth: i32,
    /// Подписка и её отпечаток: по ним видно, устарело ли отложенное событие.
    #[serde(default)]
    subscription_id: Option<Uuid>,
    #[serde(default)]
    fingerprint: Option<String>,
    #[serde(default)]
    armed_at: Option<DateTime<Utc>>,
    /// Граница отпущенного пачкой итога: у старых заданий её нет.
    #[serde(default)]
    boundary: Option<summary::Boundary>,
    /// Отпущенный после исчерпания автопинка итог.
    #[serde(default)]
    nudge_exhausted: bool,
    #[serde(default)]
    nudges: i64,
    #[serde(default)]
    asks_in_text: bool,
    /// Причина исчерпания автопинка в отпущенном итоге.
    #[serde(default)]
    reason: Option<String>,
    /// Начало простоя для предупреждения `idle_background`.
    #[serde(default)]
    idle_since: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct NoteJob {
    text: String,
    #[serde(default)]
    origin: Option<Value>,
    /// Ключ идемпотентности заметки: повтор той же паузы не ставит второй ввод.
    #[serde(default)]
    dedupe_key: Option<String>,
}

/// Событие простоя машины: текст собирается при доставке, потому что состояние цели
/// и время простоя к этому моменту могли измениться.
#[derive(Deserialize)]
struct MachineEventJob {
    target_id: Uuid,
    /// `unavailable`, `available`, `disk_low`, `disk_critical`, `mem_low`,
    /// `processes_leaked` или `lease_long_hold`.
    kind: String,
    /// Событие сторожа машины: подлежащее — машина, `target_id` — сам получатель.
    /// У заданий до сторожа поля нет, у них цель — сессия на машине.
    #[serde(default)]
    machine_id: Option<Uuid>,
    #[serde(default)]
    details: Value,
    #[serde(default)]
    outage_id: Option<Uuid>,
    #[serde(default)]
    free_gb: Option<u64>,
    #[serde(default)]
    free_pct: Option<u64>,
    #[serde(default)]
    chain_depth: i32,
}

/// Действие задания `session_task`. Разбор исчерпывающий: новое действие обязано
/// получить обработчик в `run_in_tx` и `abandon_in_tx`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Event,
    MachineEvent,
    Note,
    Spawn,
    SpawnClose,
    Cleanup,
    AlarmDeliver,
    AlarmProbe,
    Nudge,
    Continuation,
    /// Продолжение сессии после входа OpenCode; проверка та же, что у `continuation`.
    LoginResume,
    SpawnDequeue,
    SpawnAttributes,
    SettingsChange,
    SettingsExpire,
    CloudWindow,
    CloudWindowExpire,
    ReleaseChange,
    JobResult,
}

impl Action {
    #[cfg(test)]
    const ALL: [Self; 19] = [
        Self::Event,
        Self::MachineEvent,
        Self::Note,
        Self::Spawn,
        Self::SpawnClose,
        Self::Cleanup,
        Self::AlarmDeliver,
        Self::AlarmProbe,
        Self::Nudge,
        Self::Continuation,
        Self::LoginResume,
        Self::SpawnDequeue,
        Self::SpawnAttributes,
        Self::SettingsChange,
        Self::SettingsExpire,
        Self::CloudWindow,
        Self::CloudWindowExpire,
        Self::ReleaseChange,
        Self::JobResult,
    ];

    fn parse(value: &str) -> Option<Self> {
        match value {
            "event" => Some(Self::Event),
            "machine_event" => Some(Self::MachineEvent),
            "note" => Some(Self::Note),
            "spawn" => Some(Self::Spawn),
            "spawn_close" => Some(Self::SpawnClose),
            "cleanup" => Some(Self::Cleanup),
            "alarm_deliver" => Some(Self::AlarmDeliver),
            "alarm_probe" => Some(Self::AlarmProbe),
            "nudge" => Some(Self::Nudge),
            "continuation" => Some(Self::Continuation),
            "login_resume" => Some(Self::LoginResume),
            "spawn_dequeue" => Some(Self::SpawnDequeue),
            "spawn_attributes" => Some(Self::SpawnAttributes),
            "settings_change" => Some(Self::SettingsChange),
            "settings_expire" => Some(Self::SettingsExpire),
            "cloud_window" => Some(Self::CloudWindow),
            "cloud_window_expire" => Some(Self::CloudWindowExpire),
            "release_change" => Some(Self::ReleaseChange),
            "job_result" => Some(Self::JobResult),
            _ => None,
        }
    }
}

/// Создаёт крупное будущее вне кадра раздачи. Кадр создания освобождается до
/// опроса действия, поэтому при запуске делегата временные значения не занимают стек.
#[inline(never)]
fn boxed_action<'a, F, Fut>(make: F) -> Pin<Box<dyn Future<Output = Fut::Output> + Send + 'a>>
where
    F: FnOnce() -> Fut + Send + 'a,
    Fut: Future + Send + 'a,
{
    Box::pin(make())
}

/// Обычный вызов без облачной службы: карточки облака в таком задании не создаются.
#[allow(clippy::too_many_arguments)]
pub async fn run_in_tx(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    now: DateTime<Utc>,
    correlation_id: Uuid,
    registry: Option<&Registry>,
    settle: &crate::session_tools::settle::SettleConfig,
    thresholds: &crate::activity::Thresholds,
    spawn_runtime: Option<&crate::session_tools::spawn_queue::Runtime<'_>>,
    probe: Option<crate::session_tools::probe::PathProbe>,
    limits: &LimitsConfig,
    retry_delay: Duration,
) -> Result<JobOutcome, SubmitError> {
    run_in_tx_with_cloud(
        conn,
        job,
        now,
        correlation_id,
        registry,
        settle,
        thresholds,
        spawn_runtime,
        None,
        probe,
        limits,
        retry_delay,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_in_tx_with_cloud(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    now: DateTime<Utc>,
    correlation_id: Uuid,
    registry: Option<&Registry>,
    settle: &crate::session_tools::settle::SettleConfig,
    thresholds: &crate::activity::Thresholds,
    spawn_runtime: Option<&crate::session_tools::spawn_queue::Runtime<'_>>,
    cloud: Option<&Arc<crate::cloud::service::CloudService>>,
    probe: Option<crate::session_tools::probe::PathProbe>,
    limits: &LimitsConfig,
    retry_delay: Duration,
) -> Result<JobOutcome, SubmitError> {
    let Some(subscriber) = job.conversation_id else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    let Some(name) = job.payload.get("action").and_then(Value::as_str) else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    let Some(action) = Action::parse(name) else {
        return Ok(JobOutcome::Cancelled("unsupported"));
    };
    match action {
        Action::Event => {
            let Ok(event) = serde_json::from_value::<EventJob>(job.payload.clone()) else {
                return Ok(JobOutcome::Cancelled("invalid_payload"));
            };
            // Подписка создана при совпавших доменах, но домен цели или подписчика мог
            // измениться: итог чужого домена не доставляется. Подписчик узнаёт только то, что
            // ждать нечего: одна заметка на пару без названия и состояния, иначе оркестратор
            // ждал бы итог вечно. Повторное событие той же цели вторую заметку не ставит.
            if !crate::session_tools::access::hidden_from_in_tx(
                conn,
                subscriber,
                &[event.target_id],
            )
            .await?
            .is_empty()
            {
                tracing::debug!(
                    subscriber = %subscriber,
                    target = %event.target_id,
                    "subscription event dropped: the target left the domain"
                );
                return deliver(
                    conn,
                    job,
                    subscriber,
                    format!(
                        "[canterlot] Session {} is no longer available to this session: no \
                         result will arrive from it.",
                        event.target_id
                    ),
                    Some(super::origin::note_origin(event.chain_depth)),
                    Some(format!("sub_unavailable:{subscriber}:{}", event.target_id)),
                    now,
                    correlation_id,
                )
                .await;
            }
            // Удаление не ждёт лимита: подписки уже нет, второго такого события не будет.
            if event.state != "deleted"
                && let Some(at) = crate::crunch::notification_hold_in_tx(
                    conn,
                    subscriber,
                    now,
                    limits.reset_grace,
                    retry_delay,
                )
                .await?
            {
                return Ok(JobOutcome::Retry { at, poll: false });
            }
            // Пока событие ждало, подписка могла оценить более новое состояние: подписчик
            // должен услышать последнее, а не прошедшее. Удаление не гаснет никогда.
            if event.state != "deleted"
                && event.state != IDLE_BACKGROUND
                && let (Some(subscription_id), Some(fingerprint)) =
                    (event.subscription_id, event.fingerprint.as_deref())
            {
                let latest: Option<Option<String>> = sqlx::query_scalar(
                    "select last_fingerprint from session_subscriptions
                     where id=$1 and target_id=$2",
                )
                .bind(subscription_id)
                .bind(event.target_id)
                .fetch_optional(&mut *conn)
                .await?;
                if let Some(Some(latest)) = latest
                    && latest != fingerprint
                {
                    return Ok(JobOutcome::Done(json!({"skipped":"stale_event"})));
                }
            }
            if event.state == IDLE_BACKGROUND {
                let Some((text, origin)) =
                    idle_background_message(conn, job.owner_id, &event, now).await?
                else {
                    // Пока задание ждало, сессия взяла новый ход или фон кончился:
                    // предупреждение устарело, о дальнейшем скажет обычное событие.
                    return Ok(JobOutcome::Cancelled("no_longer_idle_with_background"));
                };
                return deliver(
                    conn,
                    job,
                    subscriber,
                    text,
                    Some(origin),
                    None,
                    now,
                    correlation_id,
                )
                .await;
            }
            let (text, origin) = event_message(conn, job.owner_id, &event).await?;
            deliver(
                conn,
                job,
                subscriber,
                text,
                Some(origin),
                None,
                now,
                correlation_id,
            )
            .await
        }
        Action::MachineEvent => {
            let Ok(event) = serde_json::from_value::<MachineEventJob>(job.payload.clone()) else {
                return Ok(JobOutcome::Cancelled("invalid_payload"));
            };
            let Some((text, origin)) =
                machine_event_message(conn, job.owner_id, &event, now).await?
            else {
                // Цель удалили: подписки больше нет, а отдельного события об удалении
                // подписчик уже не ждёт.
                return Ok(JobOutcome::Cancelled("target_deleted"));
            };
            deliver(
                conn,
                job,
                subscriber,
                text,
                Some(origin),
                None,
                now,
                correlation_id,
            )
            .await
        }
        Action::Note => {
            let Ok(note) = serde_json::from_value::<NoteJob>(job.payload.clone()) else {
                return Ok(JobOutcome::Cancelled("invalid_payload"));
            };
            if let Some(at) = crate::crunch::notification_hold_in_tx(
                conn,
                subscriber,
                now,
                limits.reset_grace,
                retry_delay,
            )
            .await?
            {
                return Ok(JobOutcome::Retry { at, poll: false });
            }
            deliver(
                conn,
                job,
                subscriber,
                note.text,
                note.origin,
                note.dedupe_key,
                now,
                correlation_id,
            )
            .await
        }
        Action::JobResult => {
            let Some(job_id) = job
                .payload
                .get("job_id")
                .and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())
            else {
                return Ok(JobOutcome::Cancelled("invalid_payload"));
            };
            send::lock_queue(conn, subscriber).await?;
            let Some(task) = crate::inplace_jobs::load(conn, job_id).await? else {
                return Ok(JobOutcome::Cancelled("job_missing"));
            };
            // Итог получает только тот разговор, что заказал задачу, пока он существует, не
            // в архиве и в том же домене памяти: иначе ни сообщения, ни следа. Прежняя
            // область проверяется раньше окончательного закрытия ожидания.
            if task.conversation_id != Some(subscriber) {
                return Ok(JobOutcome::Cancelled("not_the_caller"));
            }
            let Some(facts) = crate::inplace_jobs::caller_facts(conn, subscriber).await? else {
                crate::inplace_jobs::wait::close_result_wait_in_tx(
                    conn,
                    job_id,
                    "caller_deleted",
                    correlation_id,
                )
                .await?;
                return Ok(JobOutcome::Cancelled("caller_deleted"));
            };
            if facts.archived {
                crate::inplace_jobs::wait::close_result_wait_in_tx(
                    conn,
                    job_id,
                    "caller_archived",
                    correlation_id,
                )
                .await?;
                return Ok(JobOutcome::Cancelled("caller_archived"));
            }
            if facts.memory_domain.as_deref() != Some(task.domain.as_str()) {
                crate::inplace_jobs::wait::close_result_wait_in_tx(
                    conn,
                    job_id,
                    "domain_mismatch",
                    correlation_id,
                )
                .await?;
                return Ok(JobOutcome::Cancelled("domain_mismatch"));
            }
            // Ожидание уже окончательно закрыто (архив, домен, постоянный отказ доставки):
            // вернувшийся позже доступ не воскрешает доставку и не пересылает вывод.
            if task.result_closed_at.is_some() {
                return Ok(JobOutcome::Cancelled("result_wait_closed"));
            }
            if let Some(at) = crate::crunch::notification_hold_in_tx(
                conn,
                subscriber,
                now,
                limits.reset_grace,
                retry_delay,
            )
            .await?
            {
                return Ok(JobOutcome::Retry { at, poll: false });
            }
            let machine = crate::inplace_jobs::job_machine_name(conn, &task).await?;
            // Хвост вывода бывает чем угодно: текст, не прошедший проверку ввода, не должен
            // стать постоянной потерей итога, поэтому он сжимается до короткого без хвоста.
            let text = crate::inplace_jobs::message_for_delivery(&task, &machine, |text| {
                crate::delivery::submit::validate_message_content(
                    &[ContentBlock::Text {
                        text: text.to_owned(),
                    }],
                    false,
                )
                .is_ok()
            });
            let event = origin::HubEvent {
                kind: "job_result".to_owned(),
                state: Some(task.state.clone()),
                machine_id: task.machine_id,
                machine_name: Some(origin::clean_title(&machine)),
                details: Some(json!({
                    "job_id": task.id,
                    "title": task.title,
                    "exit_code": task.exit_code,
                    "duration_ms": task.duration_ms,
                    "output_bytes": task.output_bytes,
                    "truncated": task.truncated,
                    "reason": task.end_reason,
                })),
                ..origin::HubEvent::default()
            };
            let origin = origin::with_event(origin::note_origin(0), event);
            let outcome = deliver(
                conn,
                job,
                subscriber,
                text,
                Some(origin),
                Some(format!("job:{}", task.id)),
                now,
                correlation_id,
            )
            .await?;
            if let JobOutcome::Done(result) = &outcome
                && let Some(input_id) = result
                    .get("input_id")
                    .and_then(Value::as_str)
                    .and_then(|value| Uuid::parse_str(value).ok())
            {
                crate::inplace_jobs::wait::record_result_input_in_tx(conn, job_id, input_id)
                    .await?;
            }
            Ok(outcome)
        }
        Action::Spawn => {
            let routing_stale = spawn_runtime
                .map(|runtime| runtime.routing_stale)
                .unwrap_or_else(|| crate::config::RoutingConfig::default().stale_limits);
            boxed_action(|| {
                spawn::run_job(
                    conn,
                    job,
                    subscriber,
                    spawn::RunJobParams {
                        registry,
                        now,
                        routing_stale,
                        limits,
                        correlation_id,
                    },
                )
            })
            .await
        }
        Action::SpawnClose => spawn::close_job(conn, job, subscriber, correlation_id).await,
        Action::SettingsChange => {
            crate::session_tools::settings_change::run_job(
                conn,
                job,
                subscriber,
                now,
                correlation_id,
                limits,
                cloud.is_some(),
                spawn_runtime.map(|runtime| runtime.session_tools),
                registry,
            )
            .await
        }
        Action::SettingsExpire => {
            crate::session_tools::settings_change::expire_job(conn, job, subscriber, correlation_id)
                .await
        }
        Action::CloudWindow => {
            crate::session_tools::cloud_propose::run_job(
                conn,
                cloud,
                job,
                subscriber,
                now,
                correlation_id,
            )
            .await
        }
        Action::CloudWindowExpire => {
            crate::session_tools::cloud_propose::expire_job(conn, job, subscriber, correlation_id)
                .await
        }
        Action::ReleaseChange => {
            crate::releases::run_job(conn, job, subscriber, now, correlation_id).await
        }
        Action::Cleanup => {
            let recheck = spawn_runtime.map_or_else(
                || crate::config::SessionToolsConfig::default().cleanup_recheck,
                |runtime| runtime.session_tools.cleanup_recheck,
            );
            boxed_action(|| async move {
                Ok(
                    accept::cleanup_job(conn, job, subscriber, now, correlation_id, recheck)
                        .await?,
                )
            })
            .await
        }
        Action::AlarmDeliver => {
            boxed_action(|| {
                crate::session_tools::alarms::deliver_job_in_tx(conn, job, now, correlation_id)
            })
            .await
        }
        Action::AlarmProbe => Ok(crate::session_tools::alarms::probe_job_in_tx(
            conn,
            job,
            now,
            correlation_id,
            probe,
        )
        .await?),
        Action::Nudge => {
            boxed_action(|| {
                crate::session_tools::nudge::run_job_in_tx(
                    conn,
                    job,
                    now,
                    correlation_id,
                    settle,
                    thresholds,
                    probe,
                )
            })
            .await
        }
        Action::Continuation => {
            crate::session_tools::continuations::run_job_in_tx(
                conn,
                job,
                registry,
                now,
                correlation_id,
            )
            .await
        }
        Action::LoginResume => {
            crate::session_tools::continuations::run_login_job_in_tx(
                conn,
                job,
                registry,
                now,
                correlation_id,
            )
            .await
        }
        Action::SpawnAttributes => {
            let Some(target) = job
                .payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())
            else {
                return Ok(JobOutcome::Cancelled("invalid_payload"));
            };
            let owned: bool = sqlx::query_scalar(
                "select exists(select 1 from conversations where id=$1 and owner_id=$2)",
            )
            .bind(target)
            .bind(job.owner_id)
            .fetch_one(&mut *conn)
            .await?;
            if !owned {
                return Ok(JobOutcome::Cancelled("target_deleted"));
            }
            crate::conversations::emit_attributes(conn, job.owner_id, target, correlation_id)
                .await?;
            Ok(JobOutcome::Done(json!({"conversation_id": target})))
        }
        Action::SpawnDequeue => match spawn_runtime {
            Some(runtime) => {
                boxed_action(|| {
                    crate::session_tools::spawn_queue::run_job_in_tx(
                        conn,
                        job,
                        subscriber,
                        runtime,
                        now,
                        correlation_id,
                    )
                })
                .await
            }
            None => Ok(JobOutcome::Cancelled("runtime_missing")),
        },
    }
}

/// Цели уже нет, если её удалили: и своё событие об удалении, и ждавшее до него говорят одно.
async fn event_message(
    conn: &mut PgConnection,
    owner_id: Uuid,
    event: &EventJob,
) -> Result<(String, Value), sqlx::Error> {
    let id = event.target_id;
    let depth = event.chain_depth;
    // Удалённая и убранная в корзину цель не отдаёт ни названия, ни итога: только id.
    if event.state == "deleted" {
        return Ok((
            format!("[canterlot] Session {id} was deleted."),
            json!({"kind":"event","from":id,"chain_depth":depth,"event":origin::HubEvent::deleted(id)}),
        ));
    }
    let summary = summary::build_bounded(
        conn,
        owner_id,
        id,
        &event.state,
        event.armed_at,
        event.boundary.as_ref(),
    )
    .await?;
    Ok(match summary {
        Some(summary) => {
            let mut facts = summary.hub_event();
            if event.nudges > 0 {
                facts.nudges = Some(event.nudges);
            }
            if event.nudge_exhausted {
                facts.nudge_exhausted = Some(true);
            }
            if event.asks_in_text {
                facts.asks_in_text = Some(true);
            }
            if let Some(reason) = &event.reason {
                facts.reason = Some(reason.clone());
            }
            let text = summary.notice(summary::TEXT_LIMIT, Some(&facts));
            let origin = json!({"kind":"event","from":id,"title":summary.title,"harness":summary.harness,"model":summary.model,"chain_depth":depth,"event":facts});
            (text, origin)
        }
        None => (
            format!("[canterlot] Session {id} was deleted."),
            json!({"kind":"event","from":id,"chain_depth":depth,"event":origin::HubEvent::deleted(id)}),
        ),
    })
}

/// Цель для предупреждения: название, харнесс, модель, состояние, фоновые задачи, начало состояния.
type IdleTarget = (String, String, String, String, Option<i32>, DateTime<Utc>);

/// Предупреждение о простое с фоном собирается при доставке: число задач и минуты берутся
/// свежими. `None`, если цель удалена или уже не простаивает с работающим фоном.
async fn idle_background_message(
    conn: &mut PgConnection,
    owner_id: Uuid,
    event: &EventJob,
    now: DateTime<Utc>,
) -> Result<Option<(String, Value)>, sqlx::Error> {
    let id = event.target_id;
    let row: Option<IdleTarget> = sqlx::query_as(
        "select c.title,c.harness,c.model,d.activity_state::text,
                    (d.activity_evidence->>'background_work')::int,d.activity_since
             from conversations c join conversation_derived d on d.conversation_id=c.id
             where c.id=$1 and c.owner_id=$2 and c.trashed_at is null",
    )
    .bind(id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((title, harness, model, state, Some(jobs), since)) = row else {
        return Ok(None);
    };
    let jobs = u32::try_from(jobs).unwrap_or(0);
    if state != "idle" || jobs == 0 {
        return Ok(None);
    }
    let idle_since = event.idle_since.unwrap_or(since);
    let minutes = (now - idle_since).num_minutes().max(0);
    let text = summary::idle_background_text(&title, id, &harness, &model, minutes, jobs);
    let facts = origin::HubEvent {
        kind: IDLE_BACKGROUND.to_owned(),
        state: Some("idle".to_owned()),
        session_id: Some(id),
        detail: Some(format!(
            "idle for {minutes} min with {jobs} background {}",
            if jobs == 1 { "job" } else { "jobs" }
        )),
        ..origin::HubEvent::default()
    };
    let origin = json!({"kind":"event","from":id,"title":title,"harness":harness,"model":model,"chain_depth":event.chain_depth,"event":facts});
    Ok(Some((text, origin)))
}

/// Событие сторожа: текст о машине, отправитель в `origin` — сам получатель.
async fn machine_watch_message(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    event: &MachineEventJob,
    now: DateTime<Utc>,
) -> Result<Option<(String, Value)>, sqlx::Error> {
    let machine: Option<String> =
        sqlx::query_scalar("select name from machines where id=$1 and owner_id=$2")
            .bind(machine_id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    let row: Option<(String, String, String, String, String)> = sqlx::query_as(
        "select c.title,c.harness,c.model,
                coalesce(d.activity_state,'unknown'),
                coalesce(d.activity_evidence->>'reason','')
         from conversations c
         left join conversation_derived d on d.conversation_id=c.id
         where c.id=$1 and c.owner_id=$2",
    )
    .bind(event.target_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let (Some(machine), Some((title, harness, model, state, reason))) = (machine, row) else {
        return Ok(None);
    };
    let machine = super::origin::clean_title(&machine);
    let (text, kind) = match event.kind.as_str() {
        "disk_low" => (
            super::machine_text::disk(&machine, false, &event.details, now),
            "machine_disk_low",
        ),
        "disk_critical" => (
            super::machine_text::disk(&machine, true, &event.details, now),
            "machine_disk_critical",
        ),
        "mem_low" => (
            super::machine_text::memory(&machine, &event.details),
            "machine_mem_low",
        ),
        "processes_leaked" => (
            super::machine_text::leaked(&machine, &event.details),
            "machine_processes_leaked",
        ),
        "lease_long_hold" => (
            super::machine_text::lease_long_hold(&machine, &event.details),
            "lease_long_hold",
        ),
        _ => return Ok(None),
    };
    let id = event.target_id;
    let facts = super::origin::HubEvent {
        kind: kind.to_owned(),
        session_id: Some(id),
        state: Some(machine_state(&state, &reason)),
        machine_id: Some(machine_id),
        machine_name: Some(machine.clone()),
        details: Some(super::machine_text::view_details(
            &event.kind,
            &event.details,
        )),
        ..Default::default()
    };
    let origin = json!({
        "kind": "event",
        "from": id,
        "title": super::origin::clean_title(&title),
        "harness": harness,
        "model": model,
        "chain_depth": event.chain_depth,
        "event": facts,
    });
    Ok(Some((text, origin)))
}

async fn machine_event_message(
    conn: &mut PgConnection,
    owner_id: Uuid,
    event: &MachineEventJob,
    now: DateTime<Utc>,
) -> Result<Option<(String, Value)>, sqlx::Error> {
    if let Some(machine_id) = event.machine_id {
        return machine_watch_message(conn, owner_id, machine_id, event, now).await;
    }
    let row: Option<(String, String, String, String, String, String)> = sqlx::query_as(
        "select c.title,c.harness,c.model,m.name,
                coalesce(d.activity_state,'unknown'),
                coalesce(d.activity_evidence->>'reason','')
         from conversations c join machines m on m.id=c.machine_id
         left join conversation_derived d on d.conversation_id=c.id
         where c.id=$1 and c.owner_id=$2",
    )
    .bind(event.target_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((title, harness, model, machine, state, reason)) = row else {
        return Ok(None);
    };
    let title = super::origin::clean_title(&title);
    let machine = super::origin::clean_title(&machine);
    let id = event.target_id;
    let (text, state, kind) = if event.kind == "disk_low" || event.kind == "disk_critical" {
        let critical = event.kind == "disk_critical";
        let free_gb = event.free_gb.unwrap_or(0);
        let free_pct = event.free_pct.unwrap_or(0);
        (
            format!(
                "[canterlot] Machine \"{machine}\" is {}low on disk: \
                 {free_gb} GB free ({free_pct}%). Builds and new sessions may fail.",
                if critical { "critically " } else { "" }
            ),
            machine_state(&state, &reason),
            if critical {
                "machine_disk_critical"
            } else {
                "machine_disk_low"
            },
        )
    } else if event.kind == "available" {
        let state = machine_state(&state, &reason);
        (
            format!(
                "[canterlot] Machine \"{machine}\" is available again; \
                 session \"{title}\" (id {id}) is now {state}."
            ),
            state,
            "machine_available",
        )
    } else {
        let started: Option<DateTime<Utc>> =
            sqlx::query_scalar("select started_at from machine_outages where id=$1")
                .bind(event.outage_id)
                .fetch_optional(&mut *conn)
                .await?;
        let minutes = started
            .map(|at| (now - at).num_minutes().max(1))
            .unwrap_or(1);
        (
            format!(
                "[canterlot] Machine \"{machine}\" is unavailable for {minutes} min; \
                 session \"{title}\" (id {id}) state is unknown. \
                 It may resume when the machine reconnects."
            ),
            "unknown".to_owned(),
            "machine_unavailable",
        )
    };
    let origin = json!({
        "kind": "event",
        "from": id,
        "title": title,
        "harness": harness,
        "model": model,
        "chain_depth": event.chain_depth,
        "event": {"kind": kind, "session_id": id, "state": state},
    });
    Ok(Some((text, origin)))
}

/// Состояние цели словами для события о возврате машины. У сбоя называем причину:
/// потерянное исполнение видно подписчику как `failed (owner_lost)`.
fn machine_state(state: &str, reason: &str) -> String {
    match state {
        "working" => "running".to_owned(),
        "waiting_for_user" => "waiting for the owner".to_owned(),
        "quota_paused" => "paused by a limit".to_owned(),
        "failed" if !reason.is_empty() => format!("failed ({reason})"),
        "idle" | "stalled" | "failed" | "stopped" => state.to_owned(),
        _ => "unknown".to_owned(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn deliver(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    subscriber: Uuid,
    text: String,
    origin: Option<Value>,
    dedupe_key: Option<String>,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<JobOutcome, SubmitError> {
    // Заметка с ключом эпизода не повторяется, даже если задание поставлено дважды.
    let key = dedupe_key.map_or_else(|| format!("sub:{}", job.id), |key| format!("note:{key}"));
    let existing: Option<Uuid> =
        sqlx::query_scalar("select id from inputs where owner_id=$1 and idempotency_key=$2")
            .bind(job.owner_id)
            .bind(&key)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(input_id) = existing {
        return Ok(JobOutcome::Done(json!({"input_id":input_id})));
    }
    let request = SubmitInput {
        owner_id: job.owner_id,
        conversation_id: subscriber,
        idempotency_key: key,
        content: vec![ContentBlock::Text { text }],
        received_at: now,
        correlation_id,
        origin,
    };
    let submitted = if request.origin.as_ref().is_some_and(is_service_note) {
        crate::delivery::submit_service_note_in_tx(conn, &request).await?
    } else {
        submit_input_in_tx(conn, &request).await?
    };
    Ok(JobOutcome::Done(json!({"input_id":submitted.input_id})))
}

/// Служебная строка, которая не стоит отдельного хода: приём делегата и старт из
/// очереди запусков. Она остаётся в ленте и уходит агенту со следующим вводом;
/// сбои очереди и остальные события будят оркестратор как раньше.
fn is_service_note(origin: &Value) -> bool {
    let Some(event) = origin.get("event") else {
        return false;
    };
    match event.get("kind").and_then(Value::as_str) {
        Some("accepted") => true,
        Some("spawn_queue") => event.get("state").and_then(Value::as_str) == Some("started"),
        _ => false,
    }
}

/// Задание исчерпало попытки или признано негодным: то, что оно должно было закрыть, закрывается
/// здесь, в той же транзакции. Остальным видам задания закрывать нечего.
/// `true` значит, что закрытие отложено чужой блокировкой и задание надо повторить позже.
pub async fn abandon_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Option<Uuid>,
    payload: &Value,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let Some(conversation) = conversation_id else {
        return Ok(false);
    };
    let correlation_id = Uuid::now_v7();
    let Some(name) = payload.get("action").and_then(Value::as_str) else {
        return Ok(false);
    };
    let Some(action) = Action::parse(name) else {
        return Ok(false);
    };
    match action {
        // Итог задачи не держит ничего, что надо закрывать: задача остаётся у владельца.
        Action::Event | Action::Note | Action::MachineEvent => Ok(false),
        Action::JobResult => {
            let Some(job_id) = payload
                .get("job_id")
                .and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())
            else {
                return Ok(false);
            };
            send::lock_queue(conn, conversation).await?;
            let reason: Option<String> = sqlx::query_scalar(
                "select coalesce(result->>'error', result->>'reason',
                         case when state='cancelled' then 'delivery_cancelled'
                              else 'delivery_failed' end)
                 from scheduled_jobs
                 where kind='session_task' and conversation_id=$1
                   and payload->>'action'='job_result' and payload->>'job_id'=$2
                 order by case when state in ('failed','cancelled') then 0 else 1 end,
                          created_at desc, id desc
                 limit 1",
            )
            .bind(conversation)
            .bind(job_id.to_string())
            .fetch_optional(&mut *conn)
            .await?;
            let reason = reason.unwrap_or_else(|| "delivery_failed".to_owned());
            crate::inplace_jobs::wait::close_result_wait_in_tx(
                conn,
                job_id,
                &reason,
                correlation_id,
            )
            .await?;
            Ok(false)
        }
        Action::Spawn => {
            spawn::abandon_spawn_in_tx(conn, conversation, payload, now, correlation_id)
                .await
                .map(|_| false)
        }
        Action::SpawnClose => {
            spawn::abandon_close_in_tx(conn, conversation, payload, correlation_id)
                .await
                .map(|_| false)
        }
        Action::Cleanup => {
            accept::abandon_cleanup_in_tx(conn, owner_id, conversation, now, correlation_id)
                .await
                .map(|_| false)
        }
        Action::AlarmDeliver => match crate::session_tools::alarms::abandon_deliver_in_tx(
            conn,
            conversation,
            payload,
            now,
        )
        .await?
        {
            crate::session_tools::alarms::Finalization::Finalized => Ok(false),
            crate::session_tools::alarms::Finalization::Deferred => Ok(true),
        },
        // Опрос лимитов ничего не удерживает: срок будильника закроет задание `alarm`.
        Action::AlarmProbe => Ok(false),
        Action::Nudge => {
            crate::session_tools::nudge::abandon_in_tx(conn, conversation, payload, now).await
        }
        // Состояния у продолжения нет: брошенное задание оставляет только снимок,
        // чтобы шапка чата не держала ожидание.
        Action::Continuation => {
            crate::session_tools::continuations::publish_abandoned_in_tx(
                conn,
                conversation,
                correlation_id,
            )
            .await?;
            Ok(false)
        }
        Action::LoginResume => {
            crate::session_tools::continuations::publish_abandoned_in_tx(
                conn,
                conversation,
                correlation_id,
            )
            .await?;
            Ok(false)
        }
        Action::SpawnDequeue => {
            crate::session_tools::spawn_queue::abandon_in_tx(conn, conversation, payload, now)
                .await
                .map(|_| false)
        }
        // Обновление атрибутов нечего закрывать: следующее изменение опубликует их снова.
        Action::SpawnAttributes => Ok(false),
        Action::SettingsChange | Action::SettingsExpire => {
            crate::session_tools::settings_change::abandon_in_tx(
                conn,
                conversation,
                payload,
                correlation_id,
            )
            .await
            .map(|_| false)
        }
        Action::CloudWindow | Action::CloudWindowExpire => {
            crate::session_tools::cloud_propose::abandon_in_tx(
                conn,
                conversation,
                payload,
                correlation_id,
            )
            .await
            .map(|_| false)
        }
        Action::ReleaseChange => {
            crate::releases::abandon_in_tx(conn, conversation, payload, correlation_id)
                .await
                .map(|_| false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Разбор действия исчерпывающий в `abandon_in_tx`: новое действие без обработчика
    /// не собирается. Тест перечисляет те же варианты без `_`, чтобы это заметить.
    #[tokio::test]
    async fn every_action_kind_has_an_abandon_handler()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let pool = crate::testkit::db().await;
        let seed = crate::testkit::seed(&pool).await;
        let mut conn = pool.acquire().await?;
        for action in Action::ALL {
            let payload = match action {
                Action::Event => json!({"action": "event"}),
                Action::MachineEvent => json!({
                    "action": "machine_event",
                    "target_id": Uuid::now_v7(),
                    "kind": "unavailable",
                    "outage_id": Uuid::now_v7(),
                }),
                Action::Note => json!({"action": "note"}),
                Action::JobResult => json!({"action": "job_result", "job_id": Uuid::now_v7()}),
                Action::Spawn => json!({"action": "spawn", "request_id": Uuid::now_v7()}),
                Action::SpawnClose => json!({
                    "action": "spawn_close",
                    "request_id": Uuid::now_v7(),
                    "state": "decision_applied",
                    "reason": "job_failed",
                }),
                Action::Cleanup => json!({"action": "cleanup"}),
                Action::AlarmDeliver => {
                    json!({"action": "alarm_deliver", "alarm_id": Uuid::now_v7()})
                }
                Action::AlarmProbe => {
                    json!({"action": "alarm_probe", "alarm_id": Uuid::now_v7()})
                }
                Action::Nudge => json!({"action": "nudge", "fingerprint": "f"}),
                Action::Continuation => {
                    json!({"action": "continuation", "trigger_run_id": Uuid::now_v7(), "finish": "1"})
                }
                Action::LoginResume => {
                    json!({"action": "login_resume", "trigger_run_id": Uuid::now_v7(), "finish": "1"})
                }
                Action::SpawnDequeue => {
                    json!({"action": "spawn_dequeue", "queue_id": Uuid::now_v7()})
                }
                Action::SpawnAttributes => json!({
                    "action": "spawn_attributes",
                    "conversation_id": Uuid::now_v7(),
                }),
                Action::SettingsChange | Action::SettingsExpire => json!({
                    "action": match action {
                        Action::SettingsChange => "settings_change",
                        _ => "settings_expire",
                    },
                    "request_id": Uuid::now_v7(),
                }),
                Action::CloudWindow | Action::CloudWindowExpire => json!({
                    "action": match action {
                        Action::CloudWindow => "cloud_window",
                        _ => "cloud_window_expire",
                    },
                    "request_id": Uuid::now_v7(),
                }),
                Action::ReleaseChange => json!({
                    "action": "release_change",
                    "request_id": Uuid::now_v7(),
                }),
            };
            abandon_in_tx(
                &mut conn,
                seed.owner_id,
                Some(seed.conversation_id),
                &payload,
                Utc::now(),
            )
            .await?;
        }
        Ok(())
    }
}
