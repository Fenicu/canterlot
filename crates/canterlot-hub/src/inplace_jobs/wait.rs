//! Ожидание результата собственного `job_run`: связанная задача разговора с итогом
//! сообщением, решение о доставке, вход результата и зазор до начала обработки.
//!
//! Все чтения и записи идут под очередью разговора (её берут проектор, заявка,
//! завершение и квитанции ввода), поэтому проверка и смена основания сериализованы.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgConnection;
use uuid::Uuid;

use super::{Job, State, emit_changed};

const RESULT_KEY_PREFIX: &str = "note:job:";

#[derive(Debug, Default, Clone)]
pub struct WaitStatus {
    pub owner_id: Option<Uuid>,
    pub blocking: bool,
    pub handled: bool,
    pub closed_reason: Option<String>,
}

#[derive(sqlx::FromRow)]
struct WaitJob {
    id: Uuid,
    state: String,
    delivery: Option<String>,
    domain: String,
    result_input_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct WaitInput {
    id: Uuid,
    state: String,
    command_id: Uuid,
    reject_reason: Option<String>,
}

/// Оценка ожиданий разговора. При `mutate` отмечает обработанные и закрытые ожидания
/// в той же транзакции; чтение для ожидания и будильников ничего не пишет.
pub async fn status_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    now: DateTime<Utc>,
    mutate: bool,
) -> Result<WaitStatus, sqlx::Error> {
    let conversation: Option<(Uuid, Option<String>, bool)> = sqlx::query_as(
        "select owner_id, memory_domain, (archived_at is not null or trashed_at is not null)
         from conversations where id=$1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((owner_id, domain, archived_or_trashed)) = conversation else {
        return Ok(WaitStatus::default());
    };
    let mut status = WaitStatus {
        owner_id: Some(owner_id),
        ..WaitStatus::default()
    };
    let jobs: Vec<WaitJob> = sqlx::query_as(
        "select id, state, delivery, domain, result_input_id
         from jobs
         where conversation_id=$1 and owner_id=$2 and not owner_job
           and delivery is distinct from 'inline'
           and result_closed_at is null and result_handled_at is null
         order by created_at, id",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    for job in jobs {
        let scope_lost = archived_or_trashed || domain.as_deref() != Some(job.domain.as_str());
        if scope_lost {
            let reason = if archived_or_trashed {
                "archived"
            } else {
                "domain_mismatch"
            };
            if mutate {
                close_result_wait_in_tx(conn, job.id, reason, Uuid::now_v7()).await?;
            }
            status.closed_reason = Some(reason.to_owned());
            continue;
        }
        let state = State::parse(&job.state);
        if state.is_none_or(|state| !state.is_terminal()) {
            status.blocking = true;
            continue;
        }
        if job.delivery.is_none() {
            // Решение ещё не выбрано: итог может стать сообщением.
            status.blocking = true;
            continue;
        }
        let input = result_input_in_tx(conn, owner_id, conversation_id, &job).await?;
        if let Some(input) = input {
            if mutate && job.result_input_id.is_none() {
                record_result_input_in_tx(conn, job.id, input.id).await?;
            }
            match input.state.as_str() {
                "rejected" | "cancelled" => {
                    let reason = if input.state == "cancelled" {
                        "delivery_cancelled".to_owned()
                    } else {
                        let raw = input
                            .reject_reason
                            .as_deref()
                            .filter(|reason| !reason.trim().is_empty())
                            .unwrap_or("rejected");
                        format!(
                            "delivery_rejected:{}",
                            crate::delivery::receipts::sanitize_reason(raw)
                        )
                    };
                    if mutate {
                        close_result_wait_in_tx(conn, job.id, &reason, Uuid::now_v7()).await?;
                    }
                    status.closed_reason = Some(reason);
                }
                "accepted" => {
                    if processed_evidence_in_tx(conn, conversation_id, &input).await? {
                        if mutate {
                            mark_result_handled_in_tx(conn, job.id, now).await?;
                        }
                        status.handled = true;
                    } else {
                        // Приём отдельно от начала обработки: зазор ещё держит.
                        status.blocking = true;
                    }
                }
                // Неясный приём и идущая доставка остаются ожиданием.
                _ => status.blocking = true,
            }
            continue;
        }
        // Входа ещё нет: смотрим задание доставки итога.
        let task: Option<(String, Option<Value>)> = sqlx::query_as(
            "select state, result from scheduled_jobs
             where kind='session_task' and conversation_id=$1
               and payload->>'action'='job_result' and payload->>'job_id'=$2
             order by created_at desc, id desc limit 1",
        )
        .bind(conversation_id)
        .bind(job.id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        match task {
            Some((state, _)) if state == "pending" => {
                status.blocking = true;
            }
            Some((state, result)) if state == "failed" || state == "cancelled" => {
                let default = if state == "failed" {
                    "delivery_failed"
                } else {
                    "delivery_cancelled"
                };
                let reason = result
                    .as_ref()
                    .and_then(|value| value.get("error").or_else(|| value.get("reason")))
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or(default)
                    .to_owned();
                if mutate {
                    close_result_wait_in_tx(conn, job.id, &reason, Uuid::now_v7()).await?;
                }
                status.closed_reason = Some(reason);
            }
            Some(_) => {
                // Задание сработало, но входа нет: доставка завершена без ожидания.
                if mutate {
                    mark_result_handled_in_tx(conn, job.id, now).await?;
                }
                status.handled = true;
            }
            None => {
                // Старая терминальная задача без задания итога не держит простой вечно.
                if mutate {
                    mark_result_handled_in_tx(conn, job.id, now).await?;
                }
                status.handled = true;
            }
        }
    }
    Ok(status)
}

async fn result_input_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    job: &WaitJob,
) -> Result<Option<WaitInput>, sqlx::Error> {
    if let Some(id) = job.result_input_id {
        return sqlx::query_as(
            "select id, state, command_id, reject_reason
             from inputs where id=$1 and conversation_id=$2",
        )
        .bind(id)
        .bind(conversation_id)
        .fetch_optional(&mut *conn)
        .await;
    }
    let key = format!("{RESULT_KEY_PREFIX}{}", job.id);
    sqlx::query_as(
        "select id, state, command_id, reject_reason
         from inputs
         where owner_id=$1 and conversation_id=$2 and idempotency_key=$3
         order by input_seq limit 1",
    )
    .bind(owner_id)
    .bind(conversation_id)
    .bind(key)
    .fetch_optional(&mut *conn)
    .await
}

async fn processed_evidence_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input: &WaitInput,
) -> Result<bool, sqlx::Error> {
    // Приём создаёт слот и незаконченную строку runs: это ещё не обработка.
    // Доказательства — выданный блок, законченный ход или квитанция конца хода,
    // либо терминальное исполнение именно команды этого входа (ошибка хода).
    sqlx::query_scalar(
        "select exists(select 1 from blocks where input_command_id=$1)
            or exists(select 1 from runs
                      where input_command_id=$1 and finished_at is not null)
            or exists(select 1 from events
                       where conversation_id=$2 and kind='run_finished'
                         and payload->>'input_command_id'=$1::text)
            or exists(select 1 from commands c
                       join executions e on e.id=c.execution_id
                      where c.id=$1 and c.conversation_id=$2
                        and e.conversation_id=$2
                        and e.state in ('stopped','failed','owner_lost'))",
    )
    .bind(input.command_id)
    .bind(conversation_id)
    .fetch_one(&mut *conn)
    .await
}

pub async fn record_result_input_in_tx(
    conn: &mut PgConnection,
    job_id: Uuid,
    input_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update jobs set result_input_id=coalesce(result_input_id, $2)
         where id=$1 and result_input_id is null",
    )
    .bind(job_id)
    .bind(input_id)
    .execute(conn)
    .await?;
    Ok(())
}

async fn job_for_input_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    let by_column: Option<Uuid> =
        sqlx::query_scalar("select id from jobs where result_input_id=$1 and conversation_id=$2")
            .bind(input_id)
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    if by_column.is_some() {
        return Ok(by_column);
    }
    let key: Option<String> =
        sqlx::query_scalar("select idempotency_key from inputs where id=$1 and conversation_id=$2")
            .bind(input_id)
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(job_id) = key
        .as_deref()
        .and_then(|key| key.strip_prefix(RESULT_KEY_PREFIX))
        .and_then(|value| Uuid::parse_str(value).ok())
    else {
        return Ok(None);
    };
    let linked: bool = sqlx::query_scalar(
        "select exists(select 1 from jobs
         where id=$1 and conversation_id=$2 and not owner_job
           and delivery is distinct from 'inline')",
    )
    .bind(job_id)
    .bind(conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    if linked {
        record_result_input_in_tx(conn, job_id, input_id).await?;
        return Ok(Some(job_id));
    }
    Ok(None)
}

pub async fn note_input_state_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
    state: &str,
    reject_reason: Option<&str>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let Some(job_id) = job_for_input_in_tx(conn, conversation_id, input_id).await? else {
        return Ok(());
    };
    match state {
        "rejected" => {
            let raw = reject_reason
                .filter(|reason| !reason.trim().is_empty())
                .unwrap_or("rejected");
            let reason = format!(
                "delivery_rejected:{}",
                crate::delivery::receipts::sanitize_reason(raw)
            );
            close_result_wait_in_tx(conn, job_id, &reason, correlation_id).await?;
        }
        "cancelled" => {
            close_result_wait_in_tx(conn, job_id, "delivery_cancelled", correlation_id).await?;
        }
        _ => {}
    }
    Ok(())
}

/// Владелец снял неопределённость приёма итога (continue/retry): ожидание
/// закрывается с видимой причиной, повторной отправки задачи нет.
pub async fn close_unconfirmed_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let Some(job_id) = job_for_input_in_tx(conn, conversation_id, input_id).await? else {
        return Ok(());
    };
    close_result_wait_in_tx(conn, job_id, "delivery_unconfirmed", correlation_id).await?;
    Ok(())
}

pub async fn mark_handled_for_input_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let Some(job_id) = job_for_input_in_tx(conn, conversation_id, input_id).await? else {
        return Ok(());
    };
    mark_result_handled_in_tx(conn, job_id, now).await
}

/// Конец исполнения закрывает вход результата, только если он принадлежит этой команде.
pub async fn mark_handled_for_input_execution_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    input_id: Uuid,
    execution_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let belongs: bool = sqlx::query_scalar(
        "select exists(
           select 1 from inputs i join commands c on c.id=i.command_id
           where i.id=$1 and i.conversation_id=$2 and c.execution_id=$3
         )",
    )
    .bind(input_id)
    .bind(conversation_id)
    .bind(execution_id)
    .fetch_one(&mut *conn)
    .await?;
    if belongs {
        mark_handled_for_input_in_tx(conn, conversation_id, input_id, now).await?;
    }
    Ok(())
}

/// Конец исполнения: принятые, но не обработанные результаты именно этого
/// исполнения больше не будут обработаны.
pub async fn mark_accepted_results_handled_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    execution_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update jobs j
         set result_handled_at=coalesce(j.result_handled_at, $3),
             updated_at=clock_timestamp()
         where j.conversation_id=$1
           and j.result_closed_at is null and j.result_handled_at is null
           and exists (
             select 1 from inputs i
               join commands c on c.id=i.command_id
             where i.id=j.result_input_id and i.state='accepted'
               and i.conversation_id=$1 and c.execution_id=$2
           )",
    )
    .bind(conversation_id)
    .bind(execution_id)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn mark_result_handled_in_tx(
    conn: &mut PgConnection,
    job_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update jobs set result_handled_at=coalesce(result_handled_at, $2),
              updated_at=clock_timestamp()
         where id=$1 and result_closed_at is null and result_handled_at is null",
    )
    .bind(job_id)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn close_result_wait_in_tx(
    conn: &mut PgConnection,
    job_id: Uuid,
    reason: &str,
    correlation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let row: Option<Job> = sqlx::query_as(
        "update jobs set result_closed_at=coalesce(result_closed_at, clock_timestamp()),
              result_close_reason=coalesce(result_close_reason, $2),
              updated_at=clock_timestamp()
         where id=$1 and result_handled_at is null and result_closed_at is null
         returning *",
    )
    .bind(job_id)
    .bind(crate::delivery::receipts::sanitize_reason(reason))
    .fetch_optional(&mut *conn)
    .await?;
    let Some(job) = row else {
        return Ok(false);
    };
    if let Some(conversation_id) = job.conversation_id {
        sqlx::query("delete from job_wait_reservations where conversation_id=$1")
            .bind(conversation_id)
            .execute(&mut *conn)
            .await?;
    }
    emit_changed(conn, &job, correlation_id).await?;
    Ok(true)
}

pub async fn reservation_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<(String, String)>, sqlx::Error> {
    sqlx::query_as("select fingerprint, state from job_wait_reservations where conversation_id=$1")
        .bind(conversation_id)
        .fetch_optional(conn)
        .await
}

pub async fn ensure_held_reservation_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    owner_id: Uuid,
    fingerprint: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into job_wait_reservations
           (conversation_id, owner_id, fingerprint, state, created_at, updated_at)
         values ($1, $2, $3, 'held', $4, $4)
         on conflict (conversation_id) do update set
           owner_id=excluded.owner_id,
           fingerprint=excluded.fingerprint,
           state='held',
           updated_at=excluded.updated_at
         where job_wait_reservations.fingerprint is distinct from excluded.fingerprint
            or job_wait_reservations.state <> 'held'",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .bind(fingerprint)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn set_reservation_drained_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "update job_wait_reservations set state='drained', updated_at=$2
         where conversation_id=$1 and state <> 'drained'",
    )
    .bind(conversation_id)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn delete_reservation_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("delete from job_wait_reservations where conversation_id=$1")
        .bind(conversation_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Отпускание удержанного правилом идёт под очередью цели: можно и записать резерв.
pub async fn withhold_nudge_release_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    owner_id: Uuid,
    fingerprint: &str,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let status = status_in_tx(conn, conversation_id, now, true).await?;
    if status.blocking {
        ensure_held_reservation_in_tx(conn, conversation_id, owner_id, fingerprint, now).await?;
        return Ok(true);
    }
    if status.closed_reason.is_some() {
        return Ok(false);
    }
    Ok(reservation_in_tx(conn, conversation_id).await?.is_some())
}

/// Удерживать ли отпускание старого удержанного итога: пока есть обязанность
/// или резерв этого простоя, старый финал не выдаётся.
pub async fn withhold_release_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    _fingerprint: &str,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    // Вызывается и из путей без очереди цели (отмена будильника держит строку
    // будильника), поэтому только читает и не меняет ожидания.
    let status = status_in_tx(conn, conversation_id, now, false).await?;
    if status.blocking {
        return Ok(true);
    }
    if status.closed_reason.is_some() {
        return Ok(false);
    }
    Ok(reservation_in_tx(conn, conversation_id).await?.is_some())
}

/// Решение перед выпуском пинка: блокирует ли ожидание задачи и не старый ли это простой.
pub async fn blocks_nudge_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    owner_id: Uuid,
    fingerprint: &str,
    now: DateTime<Utc>,
) -> Result<Option<&'static str>, sqlx::Error> {
    let status = status_in_tx(conn, conversation_id, now, true).await?;
    if status.blocking {
        ensure_held_reservation_in_tx(conn, conversation_id, owner_id, fingerprint, now).await?;
        return Ok(Some("job_wait"));
    }
    if status.closed_reason.is_some() {
        return Ok(None);
    }
    if let Some((held, _)) = reservation_in_tx(conn, conversation_id).await?
        && held == fingerprint
    {
        return Ok(Some("old_idle"));
    }
    delete_reservation_in_tx(conn, conversation_id).await?;
    Ok(None)
}

/// Чтение для ожидания и будильников: активное ожидание или резерв этого простоя.
pub async fn suppresses_idle_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    fingerprint: &str,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let status = status_in_tx(conn, conversation_id, now, false).await?;
    if status.blocking {
        return Ok(true);
    }
    if status.closed_reason.is_some() {
        return Ok(false);
    }
    Ok(reservation_in_tx(conn, conversation_id)
        .await?
        .is_some_and(|(held, _)| held == fingerprint))
}
