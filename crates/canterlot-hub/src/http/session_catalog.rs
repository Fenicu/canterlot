//! Навыки проекта живого чата Codex, Pi или OpenCode 2.4.6: только просмотр по явному открытию.
//!
//! Хаб до запроса и после ответа сверяет снимок разговора с БД: владелец,
//! основной чат (без бокового, наследника и только-чтения), живое исполнение
//! на простое без ожидания решения, фона, сжатия и незавершённой работы.
//! Соединение, исполнение и поколение воркеру называет хаб из этого снимка;
//! с клиента не принимается ничего, кроме идентификатора разговора.
//! Ответ — только подтверждённые имена: ни путей, ни описаний, ни ключей
//! выбора. Никаких записей, повторов и фоновых запросов: один явный GET —
//! один разовый запрос живому воркеру.

use std::time::Duration;

use axum::{Json, extract::State};
use canterlot_proto::{
    limits::valid_session_catalog_name,
    worker::v1::{SessionCatalogEntryKind, SessionCatalogStatus},
};
use serde::Serialize;
use sqlx::{PgPool, Row};
use utoipa::ToSchema;
use utoipa_axum::{router::OpenApiRouter, routes};
use uuid::Uuid;

use super::{
    AppState,
    auth::Owner,
    error::{ApiError, ErrorCode},
    extract::ApiPath,
};
use crate::session::SessionCatalogFailure;

const WAIT: Duration = Duration::from_secs(5);

pub fn routes() -> OpenApiRouter<AppState> {
    OpenApiRouter::new().routes(routes!(get))
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionCatalogViewStatus {
    Ready,
    Busy,
    Unavailable,
}

#[derive(Serialize, ToSchema)]
pub struct SessionCatalogSkillView {
    /// Имя навыка проекта из живого каталога; путь и описание сюда не идут.
    pub name: String,
}

#[derive(Serialize, ToSchema)]
pub struct SessionCatalogView {
    /// `ready` — имена достоверны (пустой список значит «навыков нет»);
    /// `busy` — чат занят или обновляется; `unavailable` — достоверного
    /// источника нет, и пустым списком это не подменяют.
    pub status: SessionCatalogViewStatus,
    pub skills: Vec<SessionCatalogSkillView>,
}

impl SessionCatalogView {
    fn busy() -> Self {
        Self {
            status: SessionCatalogViewStatus::Busy,
            skills: Vec::new(),
        }
    }

    fn unavailable() -> Self {
        Self {
            status: SessionCatalogViewStatus::Unavailable,
            skills: Vec::new(),
        }
    }
}

/// Исход сверки снимка: пригоден к запросу, занят или недоступен так, что
/// показывать нечего. Чужого и отсутствующего разговора здесь нет — он 404.
enum Snapshot {
    Eligible {
        machine: Uuid,
        harness: String,
        execution: Uuid,
        generation: u64,
        since: Option<chrono::DateTime<chrono::Utc>>,
        native_thread: Option<String>,
        settings_rev: i64,
        pending_settings: serde_json::Value,
        last_turn_at: Option<String>,
    },
    Busy,
    Unavailable,
    NotFound,
}

/// Очередь в порядке: массив объектов с непустой строкой `reason`;
/// возвращает, непуст ли он. Битый вид не трактуется как пустота —
/// он недоступность.
fn queue_reasons_nonempty(value: &serde_json::Value) -> Option<bool> {
    let items = value.as_array()?;
    let wellformed = items.iter().all(|item| {
        item.get("reason")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|reason| !reason.is_empty())
    });
    wellformed.then_some(!items.is_empty())
}

/// Один снимок разговора, его очереди, производной активности и живого
/// исполнения. Никакое соединение с БД через ожидание воркера не держится:
/// вызывающий берёт снимок, отпускает соединение, а потом берёт второй.
async fn snapshot(pool: &PgPool, owner: Uuid, id: Uuid) -> Result<Snapshot, ApiError> {
    let row = sqlx::query(
        "select c.machine_id, c.harness, c.spawn_depth, c.side_of, c.permission_mode, \
                c.trashed_at, c.settings_rev, c.pending_settings, \
                q.run_slot, q.run_slot_input_id, q.pause_reasons, q.hold_reasons, \
                d.activity_state, d.activity_evidence, d.activity_since, \
                e.id as exec_id, e.generation, e.state as exec_state, e.native_conversation_id, \
                e.retired_reason is not null as retired, \
                exists(select 1 from conversation_tombstones t where t.conversation_id=c.id) as tombstoned, \
                exists(select 1 from inputs i where i.conversation_id=c.id \
                         and i.state not in ('accepted','cancelled','rejected')) as pending_input, \
                exists(select 1 from runs r where r.conversation_id=c.id and r.finished_at is null) as open_run, \
                exists(select 1 from requests r where r.conversation_id=c.id \
                         and r.state in ('open','decision_saved','decision_transmitting','decision_unconfirmed')) as open_request, \
                exists(select 1 from secret_requests sr where sr.conversation_id=c.id \
                         and sr.state in ('open','sending','delivered','lost')) as open_secret, \
                exists(select 1 from background_tasks b where b.conversation_id=c.id and b.state='running') as background, \
                exists(select 1 from compactions cp where cp.conversation_id=c.id and cp.finished_at is null) as compacting, \
                exists(select 1 from conversation_rewinds w where w.conversation_id=c.id \
                         and w.state in ('pending','dispatched')) as rewind_open, \
                exists(select 1 from conversation_rewinds w where w.conversation_id=c.id \
                         and w.state <> 'undone' and e.id is not null and w.fence_generation >= e.generation) as fenced \
           from conversations c \
           left join queue_state q on q.conversation_id=c.id \
           left join conversation_derived d on d.conversation_id=c.id \
           left join executions e on e.conversation_id=c.id \
                and e.state not in ('stopped','failed') \
          where c.id=$1 and c.owner_id=$2",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(Snapshot::NotFound);
    };
    if row.try_get::<bool, _>("tombstoned")?
        || row
            .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("trashed_at")?
            .is_some()
    {
        return Ok(Snapshot::NotFound);
    }
    let harness: String = row.try_get("harness")?;
    if !matches!(harness.as_str(), "codex" | "pi" | "opencode") {
        return Ok(Snapshot::Unavailable);
    }
    if row.try_get::<Option<Uuid>, _>("side_of")?.is_some()
        || row.try_get::<i32, _>("spawn_depth")? > 0
        || row
            .try_get::<Option<String>, _>("permission_mode")?
            .as_deref()
            == Some("read_only")
    {
        return Ok(Snapshot::Unavailable);
    }
    let Some(exec_id) = row.try_get::<Option<Uuid>, _>("exec_id")? else {
        return Ok(Snapshot::Unavailable);
    };
    let exec_state: String = row.try_get("exec_state")?;
    let generation: Option<i64> = row.try_get("generation")?;
    if exec_state == "owner_lost" {
        return Ok(Snapshot::Unavailable);
    }
    if exec_state != "running" {
        // created/starting/stopping: процесс ещё не встал или уже гаснет.
        return Ok(Snapshot::Busy);
    }
    let Some(generation) = generation.filter(|value| *value > 0) else {
        return Ok(Snapshot::Unavailable);
    };
    if row.try_get::<bool, _>("retired")? || row.try_get::<bool, _>("fenced")? {
        return Ok(Snapshot::Unavailable);
    }
    if row.try_get::<bool, _>("rewind_open")? {
        return Ok(Snapshot::Unavailable);
    }
    let activity: Option<String> = row.try_get("activity_state")?;
    let evidence: Option<serde_json::Value> = row
        .try_get::<Option<serde_json::Value>, _>("activity_evidence")
        .ok()
        .flatten();
    match activity.as_deref() {
        Some("idle") => {}
        Some("failed" | "stopped") => return Ok(Snapshot::Unavailable),
        Some(_) => return Ok(Snapshot::Busy),
        None => return Ok(Snapshot::Unavailable),
    }
    // Свидетельство обязано быть объектом ровно того состояния, что в строке:
    // противоречие не доказывает ни простоя, ни работы.
    let evidence_ok = evidence.as_ref().is_some_and(|value| {
        value.is_object()
            && value.get("kind").and_then(serde_json::Value::as_str) == Some("idle")
            // Явно мёртвый процесс при «простое» — не живой чат.
            && value.get("process_alive") != Some(&serde_json::Value::Bool(false))
            && match value.get("background_work") {
                None | Some(serde_json::Value::Null) => true,
                Some(serde_json::Value::Number(number)) => number.as_i64() == Some(0),
                _ => false,
            }
    });
    if !evidence_ok {
        return Ok(Snapshot::Unavailable);
    }
    if row.try_get::<bool, _>("background")? {
        return Ok(Snapshot::Busy);
    }
    let run_slot: Option<String> = row.try_get("run_slot")?;
    if run_slot.as_deref() != Some("free")
        || row
            .try_get::<Option<Uuid>, _>("run_slot_input_id")?
            .is_some()
    {
        return Ok(Snapshot::Busy);
    }
    let pauses: serde_json::Value = row.try_get("pause_reasons")?;
    let holds: serde_json::Value = row.try_get("hold_reasons")?;
    let (Some(paused), Some(held)) = (
        queue_reasons_nonempty(&pauses),
        queue_reasons_nonempty(&holds),
    ) else {
        return Ok(Snapshot::Unavailable);
    };
    if paused || held {
        return Ok(Snapshot::Busy);
    }
    for column in [
        "pending_input",
        "open_run",
        "open_request",
        "open_secret",
        "compacting",
    ] {
        if row.try_get::<bool, _>(column)? {
            return Ok(Snapshot::Busy);
        }
    }
    Ok(Snapshot::Eligible {
        machine: row.try_get("machine_id")?,
        harness,
        execution: exec_id,
        generation: generation as u64,
        since: row.try_get("activity_since")?,
        native_thread: row.try_get("native_conversation_id")?,
        settings_rev: row.try_get("settings_rev")?,
        pending_settings: row.try_get("pending_settings")?,
        last_turn_at: evidence
            .as_ref()
            .and_then(|value| value.get("last_turn_at"))
            .filter(|value| !value.is_null())
            .map(serde_json::Value::to_string),
    })
}

fn view_of(
    reply: Result<canterlot_proto::worker::v1::SessionCatalogReply, SessionCatalogFailure>,
    harness: &str,
) -> SessionCatalogView {
    let expected_kind = match harness {
        "codex" => SessionCatalogEntryKind::CodexProjectSkill as i32,
        "pi" => SessionCatalogEntryKind::PiProjectSkill as i32,
        "opencode" => SessionCatalogEntryKind::OpenCodeProjectSkill as i32,
        _ => return SessionCatalogView::unavailable(),
    };
    match reply {
        Err(SessionCatalogFailure::Busy) => SessionCatalogView::busy(),
        Err(_) => SessionCatalogView::unavailable(),
        Ok(reply) if reply.status == SessionCatalogStatus::Busy as i32 => {
            SessionCatalogView::busy()
        }
        Ok(reply) if reply.status == SessionCatalogStatus::Ready as i32 => {
            let mut skills = Vec::with_capacity(reply.entries.len());
            for entry in &reply.entries {
                if entry.kind != expected_kind || !valid_session_catalog_name(&entry.name) {
                    return SessionCatalogView::unavailable();
                }
                skills.push(SessionCatalogSkillView {
                    name: entry.name.clone(),
                });
            }
            SessionCatalogView {
                status: SessionCatalogViewStatus::Ready,
                skills,
            }
        }
        Ok(_) => SessionCatalogView::unavailable(),
    }
}

#[utoipa::path(get,path="/api/v1/conversations/{id}/session-catalog",tag="conversations",params(("id"=Uuid,Path)),responses((status=200,description="Имена навыков проекта живого чата только для просмотра: статус ready, busy или unavailable",body=SessionCatalogView),(status=404,description="Разговора нет у владельца")))]
async fn get(
    State(s): State<AppState>,
    o: Owner,
    ApiPath(id): ApiPath<Uuid>,
) -> Result<Json<SessionCatalogView>, ApiError> {
    let before = snapshot(&s.pool, o.owner_id, id).await?;
    // Выпускной рубильник: снимок сохраняет 404 для чужого и отсутствующего
    // разговора, дальше наружу не уходят ни запрос, ни имена, ни ручки.
    if !s.release.project_skills_catalog() {
        return match before {
            Snapshot::NotFound => Err(ApiError::new(ErrorCode::NotFound)),
            _ => Ok(Json(SessionCatalogView::unavailable())),
        };
    }
    let (
        machine,
        harness,
        execution,
        generation,
        since,
        native_thread,
        settings_rev,
        pending_settings,
        last_turn_at,
    ) = match before {
        Snapshot::NotFound => return Err(ApiError::new(ErrorCode::NotFound)),
        Snapshot::Busy => return Ok(Json(SessionCatalogView::busy())),
        Snapshot::Unavailable => return Ok(Json(SessionCatalogView::unavailable())),
        Snapshot::Eligible {
            machine,
            harness,
            execution,
            generation,
            since,
            native_thread,
            settings_rev,
            pending_settings,
            last_turn_at,
        } => (
            machine,
            harness,
            execution,
            generation,
            since,
            native_thread,
            settings_rev,
            pending_settings,
            last_turn_at,
        ),
    };
    let reply = s
        .registry
        .request_session_catalog(machine, id, execution, generation, &harness, WAIT)
        .await;
    // Второй снимок после ответа: то же исполнение и тот же момент простоя.
    // Сменившиеся момент активности, последний ход, родной тред или настройки
    // значат, что между снимками был ход или переназначение, и имена до него
    // показывать нельзя, даже если чат снова простаивает.
    let after = snapshot(&s.pool, o.owner_id, id).await?;
    match after {
        Snapshot::Eligible {
            harness: after_harness,
            execution: after_execution,
            generation: after_generation,
            since: after_since,
            native_thread: after_thread,
            settings_rev: after_rev,
            pending_settings: after_pending,
            last_turn_at: after_turn,
            ..
        } if after_harness == harness
            && after_execution == execution
            && after_generation == generation
            && after_since == since
            && after_thread == native_thread
            && after_rev == settings_rev
            && after_pending == pending_settings
            && after_turn == last_turn_at =>
        {
            Ok(Json(view_of(reply, &harness)))
        }
        Snapshot::Busy => Ok(Json(SessionCatalogView::busy())),
        _ => Ok(Json(SessionCatalogView::unavailable())),
    }
}
