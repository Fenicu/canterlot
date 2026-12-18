use std::fmt;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// Канал, по которому хабы и читатели одного процесса узнают о фиксации события.
/// Уведомление отправляется внутри того же оператора, что и запись, поэтому приходит
/// только после commit, и первый же проход pump видит строку.
pub const CHANNEL: &str = "canterlot_events";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Conversations { owner_id: Uuid },
    Conversation { id: Uuid },
    Machines { owner_id: Uuid },
    Schedules { owner_id: Uuid },
}

impl Scope {
    pub fn key(&self) -> String {
        match self {
            Self::Conversations { owner_id } => format!("owner:{owner_id}:conversations"),
            Self::Machines { owner_id } => format!("owner:{owner_id}:machines"),
            Self::Schedules { owner_id } => format!("owner:{owner_id}:schedules"),
            Self::Conversation { id } => format!("conversation:{id}"),
        }
    }
}

pub struct NewEvent {
    pub scope: Scope,
    pub kind: &'static str,
    pub conversation_id: Option<Uuid>,
    pub execution_id: Option<Uuid>,
    pub payload: Value,
    pub correlation_id: Uuid,
}

#[derive(sqlx::FromRow)]
pub struct StoredEvent {
    pub id: Uuid,
    pub scope: String,
    pub scope_seq: i64,
    pub kind: String,
    pub conversation_id: Option<Uuid>,
    pub execution_id: Option<Uuid>,
    pub payload: Value,
    pub correlation_id: Uuid,
    pub committed_at: DateTime<Utc>,
}

/// События о записях ленты: откаченная запись помечается в событии, при создании и позже.
const ITEM_KINDS: &[&str] = &[
    "block_started",
    "block_delta",
    "block_final",
    "block_incomplete",
    "block_media_attached",
    "block_file_attached",
    "block_revision_gap",
    "block_checksum_mismatch",
    "block_conflicting_final",
    "request_opened",
    "request_closed",
    "request_decided",
    "request_transmitting",
    "compaction_started",
    "compaction_finished",
    "input_state_changed",
    "attachment_state_changed",
];

/// Вызывать в транзакции изменения состояния; блокировка счётчика удерживается до commit.
/// `pg_notify` в том же операторе фиксируется вместе с событием и будит читателей только
/// после commit, поэтому не бывает уведомления о ещё не видимой строке.
pub async fn append(conn: &mut PgConnection, ev: NewEvent) -> Result<StoredEvent, sqlx::Error> {
    let scope = ev.scope.key();
    let notice = crate::bus::notice_payload(&scope, ev.kind);
    let stored: StoredEvent = sqlx::query_as(
        "with next_seq as (
             insert into scope_counters (scope, last_seq) values ($1, 1)
             on conflict (scope) do update set last_seq = scope_counters.last_seq + 1
             returning last_seq
         ), inserted as (
         insert into events (id, scope, scope_seq, kind, conversation_id, execution_id,
                             payload, correlation_id)
         select $2, $1, last_seq, $3, $4, $5,
                case when $3 = any($8) and exists(select 1 from conversation_rewinds r
                              where r.conversation_id = $4 and r.state <> 'undone')
                     then $6 || jsonb_strip_nulls(jsonb_build_object(
                                    'rewound_by', canterlot_rewound_event($4, $3, $6, last_seq)))
                     else $6 end,
                $7 from next_seq
         returning id, scope, scope_seq, kind, conversation_id, execution_id,
                   payload, correlation_id, committed_at
         )
         select i.* from inserted i
         cross join (select pg_notify($9, $10)) notification",
    )
    .bind(&scope)
    .bind(Uuid::now_v7())
    .bind(ev.kind)
    .bind(ev.conversation_id)
    .bind(ev.execution_id)
    .bind(ev.payload)
    .bind(ev.correlation_id)
    .bind(ITEM_KINDS)
    .bind(CHANNEL)
    .bind(notice)
    .fetch_one(&mut *conn)
    .await?;
    Ok(stored)
}

/// Берёт счётчик журнала области до фиксации, не дописывая событие: так путь, который
/// потом допишет событие, занимает счётчик раньше строк, которые держит встречный путь
/// после своего `append`.
pub async fn lock_scope(conn: &mut PgConnection, scope: &Scope) -> Result<(), sqlx::Error> {
    let key = scope.key();
    sqlx::query("insert into scope_counters(scope,last_seq) values($1,0) on conflict do nothing")
        .bind(&key)
        .execute(&mut *conn)
        .await?;
    sqlx::query("select scope from scope_counters where scope=$1 for update")
        .bind(key)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Строк в одном операторе удаления срока хранения.
const PURGE_BATCH: i64 = 5000;

pub async fn purge_older_than(pool: &PgPool, age: std::time::Duration) -> Result<u64, sqlx::Error> {
    purge_older_than_in_batches(pool, age, PURGE_BATCH).await
}

/// Журнал области нумерован по времени записи, поэтому устаревшие строки лежат в её начале:
/// каждая область чистится от старых к новым по первичному ключу пачками по `batch` строк,
/// без чтения всей таблицы. Пачка, где нашлась свежая строка, последняя для области.
pub async fn purge_older_than_in_batches(
    pool: &PgPool,
    age: std::time::Duration,
    batch: i64,
) -> Result<u64, sqlx::Error> {
    let cutoff: DateTime<Utc> =
        sqlx::query_scalar("select clock_timestamp() - $1 * interval '1 second'")
            .bind(age.as_secs_f64())
            .fetch_one(pool)
            .await?;
    let scopes: Vec<String> = sqlx::query_scalar("select scope from scope_counters order by scope")
        .fetch_all(pool)
        .await?;
    let mut purged = 0;
    for scope in scopes {
        loop {
            let deleted = sqlx::query(
                "with batch as (select scope, scope_seq from events where scope = $1
                                order by scope_seq limit $3)
                 delete from events e using batch b
                 where e.scope = b.scope and e.scope_seq = b.scope_seq and e.committed_at < $2",
            )
            .bind(&scope)
            .bind(cutoff)
            .bind(batch)
            .execute(pool)
            .await?
            .rows_affected();
            purged += deleted;
            if deleted < batch as u64 {
                break;
            }
        }
    }
    Ok(purged)
}

#[derive(Debug)]
pub enum ReadAfter {
    Events(Vec<StoredEvent>),
    ResyncRequired { oldest_available_seq: i64 },
}

/// Одна страница журнала и её границы из одного снимка.
pub struct EventPage {
    /// Последний выданный номер области на момент снимка.
    pub head: i64,
    /// Самый старый уцелевший номер; `Some` только у пустой страницы, чтобы не считать
    /// `min(scope_seq)` на каждом чтении.
    pub oldest: Option<i64>,
    /// Номер события, которому требовалось тело блока, а тела уже нет: нужен снимок.
    pub missing_seq: Option<i64>,
    pub events: Vec<StoredEvent>,
}

#[derive(sqlx::FromRow)]
struct PageRow {
    head: i64,
    oldest: Option<i64>,
    missing_seq: Option<i64>,
    id: Option<Uuid>,
    scope: Option<String>,
    scope_seq: Option<i64>,
    kind: Option<String>,
    conversation_id: Option<Uuid>,
    execution_id: Option<Uuid>,
    payload: Option<Value>,
    correlation_id: Option<Uuid>,
    committed_at: Option<DateTime<Utc>>,
}

/// Границы и страница одним оператором: один снимок без транзакции, `min(scope_seq)`
/// считается только когда страница пуста. При `hydrate` текст, опущенный хабом,
/// добавляется из `blocks` тем же оператором: разговор, убранный между чтением страницы
/// и восполнением, иначе отдал бы старому клиенту финал без текста.
pub async fn read_page(
    pool: &PgPool,
    scope: &Scope,
    after_seq: i64,
    limit: i64,
    hydrate: bool,
) -> Result<EventPage, sqlx::Error> {
    if after_seq < 0 || limit <= 0 {
        return Err(sqlx::Error::InvalidArgument(
            "after_seq must be nonnegative and limit must be positive".into(),
        ));
    }

    let scope = scope.key();
    let rows: Vec<PageRow> = sqlx::query_as(
        "with head as materialized (
             select coalesce((select last_seq from scope_counters where scope = $1), 0) as last_seq
         ), page as materialized (
             select id, scope, scope_seq, kind, conversation_id, execution_id,
                    payload, correlation_id, committed_at
             from events where scope = $1 and scope_seq > $2 order by scope_seq limit $3
         ), body as materialized (
             select p.id, b.content,
                    p.kind = 'block_final' and not (p.payload ? 'text') as needs
             from page p
             left join blocks b
               on p.kind = 'block_final'
              and not (p.payload ? 'text')
              and p.payload ? 'block_id'
              and b.block_id = (p.payload->>'block_id')::uuid
              and b.conversation_id = p.conversation_id
         ), oldest as (
             select case when not exists (select 1 from page)
                         then (select min(scope_seq) from events where scope = $1)
                    end as oldest_seq
         )
         select h.last_seq as head, o.oldest_seq as oldest,
                p.id, p.scope, p.scope_seq, p.kind, p.conversation_id, p.execution_id,
                case when $4 and b.needs and b.content is not null
                     then p.payload || jsonb_build_object('text', b.content, 'text_omitted', false)
                     else p.payload end as payload,
                p.correlation_id, p.committed_at,
                case when $4 and b.needs and b.content is null then p.scope_seq end as missing_seq
         from head h cross join oldest o
         left join page p on true
         left join body b on b.id = p.id
         order by p.scope_seq",
    )
    .bind(&scope)
    .bind(after_seq)
    .bind(limit)
    .bind(hydrate)
    .fetch_all(pool)
    .await?;

    let head = rows.first().map_or(0, |row| row.head);
    let oldest = rows.first().and_then(|row| row.oldest);
    let missing_seq = rows.iter().filter_map(|row| row.missing_seq).min();
    let events = rows
        .into_iter()
        .filter_map(|row| {
            Some(StoredEvent {
                id: row.id?,
                scope: row.scope?,
                scope_seq: row.scope_seq?,
                kind: row.kind?,
                conversation_id: row.conversation_id,
                execution_id: row.execution_id,
                payload: row.payload?,
                correlation_id: row.correlation_id?,
                committed_at: row.committed_at?,
            })
        })
        .collect();
    Ok(EventPage {
        head,
        oldest,
        missing_seq,
        events,
    })
}

/// Требуется ли новый снимок: курсор впереди головы или позади начала журнала.
fn resync_from(page: &EventPage, after_seq: i64) -> Result<Option<i64>, sqlx::Error> {
    let next = page
        .events
        .first()
        .map(|event| event.scope_seq)
        .or(page.oldest);
    let exhausted = || {
        page.head
            .checked_add(1)
            .ok_or_else(|| sqlx::Error::Protocol("scope sequence exhausted".into()))
    };
    if after_seq > page.head {
        return Ok(Some(match page.oldest {
            Some(oldest) => oldest,
            None => exhausted()?,
        }));
    }
    match next {
        Some(next) if after_seq < next - 1 => Ok(Some(next)),
        None if after_seq < page.head => Ok(Some(exhausted()?)),
        _ => Ok(None),
    }
}

pub async fn read_after(
    pool: &PgPool,
    scope: &Scope,
    after_seq: i64,
    limit: i64,
) -> Result<ReadAfter, sqlx::Error> {
    read(pool, scope, after_seq, limit, false).await
}

/// Старый клиент без возможности собрать текст самому: финалы, у которых хаб опустил
/// текст, получают его из блока. Пропуск воркера (`text: ""`, `text_omitted: true`)
/// остаётся старым видом и не восполняется.
pub async fn read_after_hydrated(
    pool: &PgPool,
    scope: &Scope,
    after_seq: i64,
    limit: i64,
) -> Result<ReadAfter, sqlx::Error> {
    read(pool, scope, after_seq, limit, true).await
}

async fn read(
    pool: &PgPool,
    scope: &Scope,
    after_seq: i64,
    limit: i64,
    hydrate: bool,
) -> Result<ReadAfter, sqlx::Error> {
    let page = read_page(pool, scope, after_seq, limit, hydrate).await?;
    if let Some(oldest_available_seq) = page.missing_seq {
        return Ok(ReadAfter::ResyncRequired {
            oldest_available_seq,
        });
    }
    Ok(match resync_from(&page, after_seq)? {
        Some(oldest_available_seq) => ReadAfter::ResyncRequired {
            oldest_available_seq,
        },
        None => ReadAfter::Events(page.events),
    })
}

/// Читать вместе с состоянием в одной транзакции REPEATABLE READ.
pub async fn boundary(conn: &mut PgConnection, scope: &Scope) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("select coalesce((select last_seq from scope_counters where scope = $1), 0)")
        .bind(scope.key())
        .fetch_one(conn)
        .await
}

pub async fn purge_before(
    pool: &PgPool,
    scope: &Scope,
    before_seq: i64,
) -> Result<u64, sqlx::Error> {
    Ok(
        sqlx::query("delete from events where scope = $1 and scope_seq < $2")
            .bind(scope.key())
            .bind(before_seq)
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

fn redacted_payload(value: &Value) -> Value {
    match value {
        Value::String(text) => serde_json::json!({"bytes": text.len()}),
        Value::Array(values) => Value::Array(values.iter().map(redacted_payload).collect()),
        Value::Object(values) => Value::Object(
            values
                .iter()
                .map(|(key, value)| (key.clone(), redacted_payload(value)))
                .collect(),
        ),
        value => value.clone(),
    }
}

impl fmt::Debug for NewEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewEvent")
            .field("scope", &self.scope)
            .field("kind", &self.kind)
            .field("conversation_id", &self.conversation_id)
            .field("execution_id", &self.execution_id)
            .field("payload", &redacted_payload(&self.payload))
            .field("correlation_id", &self.correlation_id)
            .finish()
    }
}

impl fmt::Debug for StoredEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredEvent")
            .field("id", &self.id)
            .field("scope", &self.scope)
            .field("scope_seq", &self.scope_seq)
            .field("kind", &self.kind)
            .field("conversation_id", &self.conversation_id)
            .field("execution_id", &self.execution_id)
            .field("payload", &redacted_payload(&self.payload))
            .field("correlation_id", &self.correlation_id)
            .field("committed_at", &self.committed_at)
            .finish()
    }
}

pub const CLIENT_KINDS: &[&str] = &[
    "input_queued",
    "input_state_changed",
    "queue_state_changed",
    "queue_paused",
    "queue_resumed",
    "execution_state_changed",
    "phase_changed",
    "run_finished",
    "run_cost_updated",
    "interrupt_state_changed",
    "block_started",
    "block_delta",
    "block_final",
    "block_incomplete",
    "adapter_diagnostic",
    "state_divergence",
    "block_revision_gap",
    "block_checksum_mismatch",
    "block_conflicting_final",
    "block_media_attached",
    "block_file_attached",
    "conversation_created",
    "conversation_updated",
    "conversation_deleted",
    "bookmark_changed",
    "conversation_settings_changed",
    "crunch_changed",
    "crunch_held",
    "crunch_woken",
    "derived_changed",
    "group_changed",
    "instruction_preset_changed",
    "message_snippet_changed",
    "scheduled_changed",
    "draft_changed",
    "alarm_changed",
    "routine_report_changed",
    "routine_report_dismissed",
    "nudge_changed",
    "continuation_changed",
    "routing_policy_changed",
    "spawn_whitelist_changed",
    "spawn_queue_changed",
    "limits_changed",
    "limits_pair_invalidated",
    "limits_providers_changed",
    "provider_status_changed",
    "limit_reached",
    "attachment_state_changed",
    "request_opened",
    "request_closed",
    "request_decided",
    "request_transmitting",
    "secret_request_changed",
    "todo_updated",
    "background_work_changed",
    "prompt_suggestion_changed",
    "suggestion_consent_changed",
    "goal_changed",
    "compaction_started",
    "compaction_finished",
    "context_changed",
    "session_model_changed",
    "session_branched",
    "session_rewound",
    "rewind_updated",
    "machine_availability_changed",
    "machine_report_updated",
    "machine_metrics",
    "machine_journal_stops_changed",
    "machine_watch_changed",
    "machine_lease_changed",
    "harness_login_changed",
    "job_changed",
    "session_jobs_changed",
    "machine_update",
    "plan_task_changed",
    "schedule_changed",
    "schedule_run_changed",
    "hidden",
    "oversized",
];

pub fn is_client_visible(kind: &str) -> bool {
    CLIENT_KINDS.contains(&kind)
}

pub fn wire_scope(scope: &Scope) -> String {
    match scope {
        Scope::Conversations { .. } => "conversations".into(),
        Scope::Machines { .. } => "machines".into(),
        Scope::Schedules { .. } => "schedules".into(),
        Scope::Conversation { id } => format!("conversation:{id}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RequestOpenedPayload {
    pub request_id: Uuid,
    pub kind: String,
    pub payload: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RequestDecidedPayload {
    pub request_id: Uuid,
    pub winner_decision_id: Uuid,
    pub decision: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RequestTransmittingPayload {
    pub request_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RequestClosedPayload {
    pub request_id: Uuid,
    pub reason: String,
}

#[derive(Clone, serde::Serialize, utoipa::ToSchema)]
pub struct WireEvent {
    pub v: u8,
    pub id: Uuid,
    pub scope: String,
    pub scope_seq: String,
    pub scope_seq_from: String,
    pub committed_at: String,
    pub committed_at_from: String,
    pub kind: String,
    pub conversation_id: Option<Uuid>,
    pub execution_id: Option<Uuid>,
    pub payload: Value,
    pub correlation_id: Uuid,
}

impl fmt::Debug for WireEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireEvent")
            .field("id", &self.id)
            .field("scope", &self.scope)
            .field("scope_seq", &self.scope_seq)
            .field("kind", &self.kind)
            .field("payload", &redacted_payload(&self.payload))
            .finish()
    }
}

fn payload_seqs(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                if (key == "seq" || key.ends_with("_seq")) && value.is_number() {
                    *value = Value::String(value.to_string());
                } else {
                    payload_seqs(value);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(payload_seqs),
        _ => {}
    }
}

pub fn project_for_client(events: Vec<StoredEvent>) -> Vec<WireEvent> {
    let mut result: Vec<WireEvent> = Vec::with_capacity(events.len());
    let mut previous_scope = String::new();
    let mut previous_seq = None;
    for e in events {
        let hidden = e.kind == "hidden" || !is_client_visible(&e.kind);
        let at = crate::conversations::time(e.committed_at);
        if hidden
            && previous_scope == e.scope
            && previous_seq == e.scope_seq.checked_sub(1)
            && let Some(last) = result.last_mut().filter(|last| last.kind == "hidden")
        {
            last.scope_seq = e.scope_seq.to_string();
            last.committed_at = at;
            previous_seq = Some(e.scope_seq);
            continue;
        }
        let scope = if e.scope.starts_with("conversation:") {
            e.scope.clone()
        } else if e.scope.ends_with(":machines") {
            "machines".into()
        } else if e.scope.ends_with(":schedules") {
            "schedules".into()
        } else {
            "conversations".into()
        };
        previous_scope = e.scope;
        previous_seq = Some(e.scope_seq);
        let mut payload = if hidden {
            serde_json::json!({})
        } else {
            e.payload
        };
        payload_seqs(&mut payload);
        result.push(WireEvent {
            v: 1,
            id: e.id,
            scope,
            scope_seq: e.scope_seq.to_string(),
            scope_seq_from: e.scope_seq.to_string(),
            committed_at: at.clone(),
            committed_at_from: at,
            kind: if hidden { "hidden".into() } else { e.kind },
            conversation_id: if hidden { None } else { e.conversation_id },
            execution_id: if hidden { None } else { e.execution_id },
            payload,
            correlation_id: e.correlation_id,
        });
    }
    result
}

pub struct EventRange {
    pub head: i64,
    pub result: ReadAfter,
    pub cursor_ahead: bool,
}

pub async fn range(
    pool: &PgPool,
    scope: &Scope,
    after: i64,
    limit: i64,
) -> Result<EventRange, sqlx::Error> {
    if after < 0 || !(1..=256).contains(&limit) {
        return Err(sqlx::Error::InvalidArgument("invalid event range".into()));
    }
    let page = read_page(pool, scope, after, limit, true).await?;
    let head = page.head;
    let cursor_ahead = after > head;
    let missing_seq = page.missing_seq;
    let oldest = page
        .events
        .first()
        .map(|event| event.scope_seq)
        .or(page.oldest)
        .unwrap_or(head.saturating_add(1));
    let result = if let Some(oldest_available_seq) = missing_seq {
        // Тело опущенного финала уже убрано: компактный вид старому клиенту не годится.
        ReadAfter::ResyncRequired {
            oldest_available_seq,
        }
    } else if cursor_ahead || after < oldest - 1 {
        ReadAfter::ResyncRequired {
            oldest_available_seq: oldest,
        }
    } else {
        ReadAfter::Events(page.events)
    };
    Ok(EventRange {
        head,
        result,
        cursor_ahead,
    })
}
