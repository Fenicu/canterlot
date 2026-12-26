//! Автоматическое продолжение после временной ошибки API.
//!
//! Ход, прерванный временной ошибкой API, не должен ждать владельца: хаб
//! сам отправляет короткое продолжение через 1, 3 и 10 минут, не больше трёх подряд.
//!
//! Хранимого состояния серии нет. Конец хода R (ввод I) ставит одно задание
//! `session_task` с ключом «R и номер его конца», а номер попытки — число
//! автоматических вводов подряд в хвосте истории разговора до I включительно. При
//! срабатывании задание под очередью разговора проверяет, что после R ничего не
//! случилось: тот же конец хода, нет ввода после I ни в каком состоянии (служебные
//! заметки не в счёт), нет пометки остановки, исполнение то же и не отгорожено,
//! очередь пуста, не стоит и слот свободен, нет своего хода CLI без слота и ввода,
//! диспетчер не вывел удержание из лимитов или песочницы, сессия не в архиве, не в
//! корзине и не принимается, с архива её не снимали после постановки, настройка
//! включена и не менялась после постановки, машина доступна и не обрывалась. Любое
//! вмешательство оставляет след в истории, поэтому другим путям (ввод, прерывание,
//! остановка, приём, откат, уход машины) снимать задание не нужно.
//!
//! Блокировки: конец хода не берёт ничего сверх очереди, которую уже держит приём
//! журнала; задание — свою строку (её берёт планировщик), очередь разговора и строку
//! настройки `FOR SHARE`. Сохранение настройки держит только её строку.

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, types::Json};
use utoipa::ToSchema;
use uuid::Uuid;

use super::send;
use crate::{
    crunch::JobOutcome,
    delivery::{
        ContentBlock, SubmitError, SubmitInput, submit_input_in_tx, submit_service_note_in_tx,
    },
    events::{self, NewEvent, Scope},
    executions,
    model::{HoldReason, PauseReason, RunSlot},
    scheduler::ClaimedJob,
    session::{Availability, Registry},
};

/// Сколько автоматических продолжений подряд делает хаб.
pub const MAX_ATTEMPTS: usize = 3;
/// Паузы перед первым, вторым и третьим продолжением.
const PAUSES_MINUTES: [i64; MAX_ATTEMPTS] = [1, 3, 10];
/// Категории, после которых сессию имеет смысл продолжить самим.
const RETRYABLE: [&str; 2] = ["overloaded", "server_error"];

/// Временный отказ: его продолжает `continuations`, а не правило повторов.
pub(crate) fn is_retryable(failure: &crate::delivery::repeated_failure::Failure) -> bool {
    failure.transport || RETRYABLE.contains(&failure.category.as_str())
}
/// Машина без авторитетного ответа (хаб только что запущен, воркер ещё не сверился):
/// задание ждёт столько раз по столько секунд, потом сдаётся.
const MAX_WAITS: i64 = 10;
const WAIT_SECONDS: i64 = 30;
/// Ключ заметки о сдаче: одна на ход.
const GAVE_UP_KEY: &str = "continuation-gave-up:";

/// Настройка владельца «Продолжать после временной ошибки API»; строки нет — включена.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ContinuationSettings {
    pub enabled: bool,
}

pub async fn settings(
    conn: &mut PgConnection,
    owner_id: Uuid,
) -> Result<ContinuationSettings, sqlx::Error> {
    let enabled: Option<bool> =
        sqlx::query_scalar("select enabled from continuation_settings where owner_id=$1")
            .bind(owner_id)
            .fetch_optional(conn)
            .await?;
    Ok(ContinuationSettings {
        enabled: enabled.unwrap_or(true),
    })
}

/// Сохранение настройки. Ожидающие задания не трогаются: при срабатывании они читают
/// эту строку `FOR SHARE` и сдаются, если настройка выключена или менялась после их
/// постановки.
pub async fn replace_settings_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    next: ContinuationSettings,
) -> Result<ContinuationSettings, sqlx::Error> {
    sqlx::query(
        "insert into continuation_settings(owner_id,enabled) values($1,$2)
         on conflict(owner_id) do update
         set enabled=excluded.enabled,updated_at=clock_timestamp()",
    )
    .bind(owner_id)
    .bind(next.enabled)
    .execute(&mut *conn)
    .await?;
    settings(conn, owner_id).await
}

/// Вид ожидания для шапки чата и событие `continuation_changed`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ContinuationView {
    pub session_id: Uuid,
    /// `pending` — задание ждёт срока, `exhausted` — три продолжения подряд не помогли,
    /// `idle` — ждать нечего.
    pub state: String,
    /// Сколько автоматических продолжений серии уже отправлено.
    pub attempts: i32,
    pub category: Option<String>,
    /// Срок в RFC 3339; `None` — продолжение не ждёт.
    pub due_at: Option<String>,
    /// Почему вид изменился; в снимке пусто.
    pub detail: Option<String>,
}

fn wire(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

impl ContinuationView {
    fn idle(session_id: Uuid, detail: &str) -> Self {
        Self {
            session_id,
            state: "idle".into(),
            attempts: 0,
            category: None,
            due_at: None,
            detail: Some(detail.into()),
        }
    }
}

async fn publish_in_tx(
    conn: &mut PgConnection,
    view: &ContinuationView,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    events::append(
        conn,
        NewEvent {
            scope: Scope::Conversation {
                id: view.session_id,
            },
            kind: "continuation_changed",
            conversation_id: Some(view.session_id),
            execution_id: None,
            payload: serde_json::to_value(view).unwrap_or(Value::Null),
            correlation_id,
        },
    )
    .await?;
    Ok(())
}

/// Ожидание или исчерпанная серия для снимка чата; `None` — показывать нечего. Вид
/// выводится из истории: задание ждёт, пока его ход не кончился заново и после него
/// не было ввода, поэтому вмешательство гасит вид без отдельной записи.
pub async fn snapshot_in_tx(
    conn: &mut PgConnection,
    target_id: Uuid,
) -> Result<Option<ContinuationView>, sqlx::Error> {
    snapshot_from_in_tx(conn, target_id, None, None).await
}

/// Снимок так, как его видно до ввода `before`: новые вводы этого ввода и позже не
/// считаются. Нужен, чтобы отличить снятие ожидания от первого ввода в разговоре.
/// `skip_job` исключает задание, которое эта транзакция сейчас закрывает.
async fn snapshot_from_in_tx(
    conn: &mut PgConnection,
    target_id: Uuid,
    before: Option<i64>,
    skip_job: Option<Uuid>,
) -> Result<Option<ContinuationView>, sqlx::Error> {
    let pending: Option<(DateTime<Utc>, Value)> = sqlx::query_as(
        "select j.run_at,j.payload from scheduled_jobs j
         join runs r on r.conversation_id=j.conversation_id
                    and r.input_command_id::text=j.payload->>'trigger_run_id'
         join inputs i on i.command_id=r.input_command_id
         join executions e on e.id=r.execution_id and e.conversation_id=r.conversation_id
         where e.generation=(select max(x.generation) from executions x where x.conversation_id=$1)
           and j.conversation_id=$1 and j.kind='session_task' and j.state='pending'
           and j.payload->>'action'='continuation'
           and ($3::uuid is null or j.id<>$3)
           and ($2::bigint is null or i.input_seq<$2)
           and r.finish_count::text=j.payload->>'finish'
           and not exists(select 1 from inputs n where n.conversation_id=j.conversation_id
                            and n.input_seq>i.input_seq
                            and ($2::bigint is null or n.input_seq<$2)
                            and not n.service_note)
         order by j.run_at desc limit 1",
    )
    .bind(target_id)
    .bind(before)
    .bind(skip_job)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((due_at, payload)) = pending {
        let payload: JobPayload = serde_json::from_value(payload).unwrap_or_default();
        return Ok(Some(ContinuationView {
            session_id: target_id,
            state: "pending".into(),
            attempts: payload.attempt.saturating_sub(1),
            category: payload.category,
            due_at: Some(wire(due_at)),
            detail: None,
        }));
    }
    // Заметка о сдаче, после которой не было ввода.
    let gave_up: Option<Option<String>> = sqlx::query_scalar(
        "select g.origin->'event'->>'detail' from inputs g
         join runs r on r.conversation_id=g.conversation_id
                    and g.idempotency_key=($2 || r.input_command_id::text)
         join executions e on e.id=r.execution_id and e.conversation_id=r.conversation_id
         where g.conversation_id=$1 and g.service_note
           and e.generation=(select max(x.generation) from executions x where x.conversation_id=$1)
           and ($3::bigint is null or g.input_seq<$3)
           and not exists(select 1 from inputs n where n.conversation_id=g.conversation_id
                            and n.input_seq>g.input_seq
                            and ($3::bigint is null or n.input_seq<$3)
                            and not n.service_note)
         order by g.input_seq desc limit 1",
    )
    .bind(target_id)
    .bind(GAVE_UP_KEY)
    .bind(before)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(gave_up.map(|category| ContinuationView {
        session_id: target_id,
        state: "exhausted".into(),
        attempts: MAX_ATTEMPTS as i32,
        category,
        due_at: None,
        detail: None,
    }))
}

/// Ввод не от самого продолжения: ожидающее задание уже не сработает (ввод после хода),
/// а шапке чата лучше узнать об этом сразу. Только событие по чтению без замков
/// заданий; правильность на нём не держится.
pub async fn on_input_in_tx(
    conn: &mut PgConnection,
    target_id: Uuid,
    input_seq: i64,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    // Первый ввод в разговоре ничего не снимает: событие шлём, только если до него
    // шапка что-то показывала.
    if snapshot_from_in_tx(conn, target_id, Some(input_seq), None)
        .await?
        .is_some()
    {
        publish_current_in_tx(conn, target_id, "input", None, correlation_id).await?;
    }
    Ok(())
}

/// Снимок после изменения: шапка получает то, что осталось, а не заранее заданный
/// `idle`. Так устаревшее задание не гасит вид более нового, а снятое `exhausted`
/// видно сразу.
async fn publish_current_in_tx(
    conn: &mut PgConnection,
    target_id: Uuid,
    detail: &str,
    skip_job: Option<Uuid>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let view = match snapshot_from_in_tx(conn, target_id, None, skip_job).await? {
        Some(mut view) => {
            view.detail = Some(detail.into());
            view
        }
        None => ContinuationView::idle(target_id, detail),
    };
    publish_in_tx(conn, &view, correlation_id).await
}

/// Задание брошено после отказов: состояние снова выводится из истории.
pub async fn publish_abandoned_in_tx(
    conn: &mut PgConnection,
    target_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    publish_current_in_tx(conn, target_id, "job_failed", None, correlation_id).await
}

/// Сколько автоматических продолжений подряд стоит в истории до ввода `input_seq`
/// включительно. Служебные заметки не считаются и серию не рвут; отменённое или
/// отклонённое продолжение до модели не дошло и попыткой не считается. Любой другой
/// ввод (владелец, агент, родитель, расписание) серию заканчивает.
async fn attempts_before(
    conn: &mut PgConnection,
    target_id: Uuid,
    input_seq: i64,
) -> Result<usize, sqlx::Error> {
    let tail: Vec<(Option<String>, String)> = sqlx::query_as(
        "select origin->>'kind',state from inputs
         where conversation_id=$1 and input_seq<=$2 and not service_note
         order by input_seq desc limit 32",
    )
    .bind(target_id)
    .bind(input_seq)
    .fetch_all(conn)
    .await?;
    let mut attempts = 0;
    for (kind, state) in tail {
        // Толчок и будильник ставит сам хаб: они не вмешательство владельца и
        // серию не заканчивают, как служебные заметки.
        if matches!(kind.as_deref(), Some("nudge" | "alarm")) {
            continue;
        }
        if kind.as_deref() != Some("continuation") {
            break;
        }
        if !matches!(state.as_str(), "cancelled" | "rejected") {
            attempts += 1;
        }
    }
    Ok(attempts)
}

/// Конец хода: временная ошибка ставит одно задание на этот конец, предел серии —
/// заметку о сдаче. Вызывается приёмом журнала под очередью разговора и только для
/// нового конца хода (`runs::finish_in_tx` вернул `true`).
pub(crate) async fn on_turn_end_in_tx(
    conn: &mut PgConnection,
    target_id: Uuid,
    input_command_id: Uuid,
    end: i32,
    failure: &crate::delivery::repeated_failure::Failure,
    finished_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    use canterlot_proto::worker::v1::RunEnd;
    let category = failure.category.as_str();
    if RunEnd::try_from(end) != Ok(RunEnd::Failed) || !is_retryable(failure) {
        return Ok(());
    }
    let facts: Option<(Uuid, i64, i32, bool, bool, bool)> = sqlx::query_as(
        "select c.owner_id,i.input_seq,r.finish_count,
                (c.trashed_at is not null or c.archived_at is not null
                 or c.accepted_at is not null) as gone,
                exists(select 1 from inputs n where n.conversation_id=c.id
                         and n.input_seq>i.input_seq and not n.service_note
                         and coalesce(n.origin->>'kind','') not in ('nudge','alarm')
                         and not (coalesce(n.origin->>'kind','')='continuation'
                                  and n.state in ('cancelled','rejected'))) as newer_input,
                (e.owner_stop_requested
                 or coalesce(e.owner_stop_input_seq,0)>=i.input_seq) as owner_stop
         from runs r
         join conversations c on c.id=r.conversation_id
         join inputs i on i.command_id=r.input_command_id and i.conversation_id=r.conversation_id
         join executions e on e.id=r.execution_id and e.conversation_id=c.id
         where r.input_command_id=$1 and r.conversation_id=$2
           and e.generation=(select max(x.generation) from executions x where x.conversation_id=c.id)",
    )
    .bind(input_command_id)
    .bind(target_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((owner_id, input_seq, finish, gone, newer_input, owner_stop)) = facts else {
        return Ok(());
    };
    // Чтение без замка: встречное сохранение задание всё равно увидит при срабатывании.
    if gone || !settings(conn, owner_id).await?.enabled {
        return Ok(());
    }
    // Поздний конец хода не ставит задание и не выдаёт постоянную заметку, если после
    // хода уже был ввод владельца, агента или расписания либо встала остановка. Толчок
    // и будильник здесь прозрачны: их ставит хаб, и серия продолжается.
    if newer_input || owner_stop {
        return Ok(());
    }
    let attempts = attempts_before(conn, target_id, input_seq).await?;
    let correlation_id = Uuid::now_v7();
    if attempts >= MAX_ATTEMPTS {
        return give_up_in_tx(
            conn,
            owner_id,
            target_id,
            input_command_id,
            category,
            now,
            correlation_id,
        )
        .await;
    }
    // Поздний конец хода (журнал догнал после обрыва) не срабатывает сразу: пауза
    // отсчитывается от срока не раньше текущего момента, а не от минуты назад.
    let due_at = finished_at.max(now) + TimeDelta::minutes(PAUSES_MINUTES[attempts]);
    let payload = json!({
        "action": "continuation",
        "trigger_run_id": input_command_id,
        "finish": finish.to_string(),
        "attempt": attempts + 1,
        "category": category,
    });
    let inserted = sqlx::query(
        "insert into scheduled_jobs(id,kind,owner_id,conversation_id,run_at,payload)
         values($1,'session_task',$2,$3,$4,$5)
         on conflict ((payload->>'trigger_run_id'),(payload->>'finish'))
           where kind='session_task' and payload->>'action'='continuation'
         do nothing",
    )
    .bind(Uuid::now_v7())
    .bind(owner_id)
    .bind(target_id)
    .bind(due_at)
    .bind(&payload)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted > 0 {
        publish_in_tx(
            conn,
            &ContinuationView {
                session_id: target_id,
                state: "pending".into(),
                attempts: attempts as i32,
                category: Some(category.into()),
                due_at: Some(wire(due_at)),
                detail: Some("scheduled".into()),
            },
            correlation_id,
        )
        .await?;
    }
    Ok(())
}

/// Три продолжения подряд не помогли: видимая строка в ленте, не больше одной на ход.
/// Служебная заметка не начинает ход и уходит агенту приставкой к следующему вводу.
async fn give_up_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    target_id: Uuid,
    run_id: Uuid,
    category: &str,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let key = format!("{GAVE_UP_KEY}{run_id}");
    let exists: bool = sqlx::query_scalar(
        "select exists(select 1 from inputs where conversation_id=$1 and service_note
           and idempotency_key=$2)",
    )
    .bind(target_id)
    .bind(&key)
    .fetch_one(&mut *conn)
    .await?;
    if exists {
        return Ok(());
    }
    submit_service_note_in_tx(
        conn,
        &SubmitInput {
            owner_id,
            conversation_id: target_id,
            idempotency_key: key,
            content: vec![ContentBlock::Text {
                text: format!(
                    "[canterlot] No automatic continuation left: the API error ({category}) \
                     repeated three times. This session needs attention."
                ),
            }],
            received_at: now,
            correlation_id,
            origin: Some(json!({
                "kind": "event",
                "chain_depth": 0,
                "event": {
                    "kind": "continuation_gave_up",
                    "session_id": target_id,
                    "detail": category,
                },
            })),
        },
    )
    .await
    .map_err(|error| match error {
        SubmitError::Db(error) => error,
        _ => sqlx::Error::Protocol("continuation_note_failed".into()),
    })?;
    publish_in_tx(
        conn,
        &ContinuationView {
            session_id: target_id,
            state: "exhausted".into(),
            attempts: MAX_ATTEMPTS as i32,
            category: Some(category.into()),
            due_at: None,
            detail: Some("gave_up".into()),
        },
        correlation_id,
    )
    .await
}

#[derive(Default, Deserialize)]
struct JobPayload {
    #[serde(default)]
    trigger_run_id: Option<Uuid>,
    #[serde(default)]
    finish: Option<String>,
    #[serde(default)]
    attempt: i32,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    waits: i64,
}

#[derive(sqlx::FromRow)]
struct FireFacts {
    owner_id: Uuid,
    machine_id: Uuid,
    gone: bool,
    accepting: bool,
    execution_id: Uuid,
    finish_count: i32,
    newer_input: bool,
    owner_stop: bool,
    current_generation: bool,
    execution_state: String,
    run_slot: String,
    run_slot_input_id: Option<Uuid>,
    run_slot_attempt: Option<i32>,
    pause_reasons: Json<Vec<PauseReason>>,
    journal_fatal_pause: bool,
    hold_reasons: Json<Vec<HoldReason>>,
    queued: bool,
    availability: String,
    disconnected_at: Option<DateTime<Utc>>,
    archive_changed_at: Option<DateTime<Utc>>,
    job_created_at: DateTime<Utc>,
    run_outcome: Option<String>,
    model_requested: Option<String>,
}

/// Что сейчас известно о машине.
enum Machine {
    Ready,
    /// Оборвалась после постановки задания.
    Gone,
    /// Авторитетного ответа нет: хаб только что запущен или воркер ещё не сверился.
    Unknown,
}

fn machine_state(facts: &FireFacts, registry: Option<&Registry>) -> Machine {
    // Обрыв после постановки: исполнение могло его пережить, а могло и нет, и будить
    // сессию старым заданием через обрыв нельзя. Первый проход после старта хаба это
    // поле не пишет: перезапуск хаба — неизвестность, а не обрыв.
    if facts
        .disconnected_at
        .is_some_and(|at| at > facts.job_created_at)
    {
        return Machine::Gone;
    }
    let ready = match registry {
        Some(registry) => {
            registry.availability(facts.machine_id) == Availability::Available
                && registry.is_reconciled(facts.machine_id)
        }
        None => facts.availability == "available",
    };
    if ready {
        Machine::Ready
    } else {
        Machine::Unknown
    }
}

/// Задание `continuation`: одна проверка под очередью разговора и обычная отправка.
pub async fn run_job_in_tx(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    registry: Option<&Registry>,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<JobOutcome, SubmitError> {
    resume_job_in_tx(
        conn,
        job,
        registry,
        now,
        correlation_id,
        ResumeKind::Transient,
    )
    .await
}

/// Продолжение после входа OpenCode: та же проверка «ничего не случилось с тех пор»,
/// другой текст модели и другой ключ идемпотентности.
pub async fn run_login_job_in_tx(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    registry: Option<&Registry>,
    now: DateTime<Utc>,
    correlation_id: Uuid,
) -> Result<JobOutcome, SubmitError> {
    resume_job_in_tx(conn, job, registry, now, correlation_id, ResumeKind::Login).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResumeKind {
    Transient,
    Login,
}

impl ResumeKind {
    fn category(self, payload: &JobPayload) -> String {
        match self {
            Self::Transient => payload
                .category
                .clone()
                .unwrap_or_else(|| "server_error".into()),
            Self::Login => "login".into(),
        }
    }

    fn text(self, category: &str) -> String {
        match self {
            Self::Transient => format!(
                "[canterlot] The previous turn stopped on a transient API error ({category}). \
                 Continue from where you stopped."
            ),
            Self::Login => "[canterlot] The owner has signed in to OpenCode again. \
                             Continue from where you stopped."
                .into(),
        }
    }

    fn origin_kind(self) -> &'static str {
        match self {
            Self::Transient => "continuation",
            Self::Login => "login_resume",
        }
    }

    fn idempotency_prefix(self) -> &'static str {
        match self {
            Self::Transient => "continuation",
            Self::Login => "login_resume",
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn resume_job_in_tx(
    conn: &mut PgConnection,
    job: &ClaimedJob,
    registry: Option<&Registry>,
    now: DateTime<Utc>,
    correlation_id: Uuid,
    kind: ResumeKind,
) -> Result<JobOutcome, SubmitError> {
    let Some(target) = job.conversation_id else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    let Ok(payload) = serde_json::from_value::<JobPayload>(job.payload.clone()) else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    let (Some(run_id), Some(finish)) = (payload.trigger_run_id, payload.finish.as_deref()) else {
        return Ok(JobOutcome::Cancelled("invalid_payload"));
    };
    // Порядок: строка задания (взял планировщик) → строки провайдера → очередь →
    // строка настройки. Строки старой и новой пар берутся до очереди.
    let owner: Option<Uuid> = sqlx::query_scalar("select owner_id from conversations where id=$1")
        .bind(target)
        .fetch_optional(&mut *conn)
        .await?;
    if let Some(owner) = owner {
        crate::executions::share_provider_in_tx(conn, owner, target)
            .await
            .map_err(SubmitError::Db)?;
    }
    send::lock_queue(conn, target).await?;
    let facts: Option<FireFacts> = sqlx::query_as(
        "select c.owner_id,c.machine_id,
                (c.trashed_at is not null or c.archived_at is not null
                 or c.accepted_at is not null) as gone,
                (coalesce(c.worktree->>'state','')='removing'
                 or exists(select 1 from scheduled_jobs cj where cj.conversation_id=c.id
                             and cj.kind='session_task' and cj.state='pending'
                             and cj.payload->>'action'='cleanup')) as accepting,
                r.execution_id,r.finish_count,
                exists(select 1 from inputs n where n.conversation_id=c.id
                         and n.input_seq>i.input_seq and not n.service_note) as newer_input,
                (e.owner_stop_requested
                 or coalesce(e.owner_stop_input_seq,0)>=i.input_seq) as owner_stop,
                e.generation=(select max(x.generation) from executions x
                               where x.conversation_id=c.id) as current_generation,
                e.state as execution_state,
                q.run_slot,q.run_slot_input_id,q.run_slot_attempt,q.pause_reasons,q.hold_reasons,
                q.journal_fatal_pause,
                exists(select 1 from inputs qi where qi.conversation_id=c.id
                         and qi.state='queued') as queued,
                m.availability,m.disconnected_at,
                c.archive_changed_at,
                (select created_at from scheduled_jobs where id=$3) as job_created_at,
                r.outcome as run_outcome,e.model_requested
         from runs r
         join conversations c on c.id=r.conversation_id
         join inputs i on i.command_id=r.input_command_id and i.conversation_id=r.conversation_id
         join executions e on e.id=r.execution_id
         join queue_state q on q.conversation_id=c.id
         join machines m on m.id=c.machine_id
         where r.input_command_id=$1 and r.conversation_id=$2",
    )
    .bind(run_id)
    .bind(target)
    .bind(job.id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(facts) = facts else {
        return drop_in_tx(conn, target, job.id, "session_gone", correlation_id).await;
    };
    // Остановленное отказом входа исполнение начинает заново; пауза `fatal_error` и
    // удержание `NoLiveExecution` — это и есть отказ, с которым владелец борется входом.
    // Остальные паузы и удержания остаются и по-прежнему мешают.
    let restarting = kind == ResumeKind::Login
        && !facts.journal_fatal_pause
        && matches!(
            facts.execution_state.as_str(),
            "failed" | "stopped" | "owner_lost"
        );
    let paused = facts
        .pause_reasons
        .0
        .iter()
        .any(|reason| !(restarting && *reason == PauseReason::FatalError));
    let held = facts
        .hold_reasons
        .0
        .iter()
        .any(|reason| !(restarting && *reason == HoldReason::NoLiveExecution));
    let slot = RunSlot::from_columns(
        &facts.run_slot,
        facts.run_slot_input_id,
        facts.run_slot_attempt,
    )
    .map_err(|_| sqlx::Error::Protocol("invalid run slot".into()))?;
    // Новый ход начинается только с нового ввода, поэтому ввод после I (в любом
    // состоянии, кроме служебной заметки) означает и то, что R уже не последний ход.
    // Снятие с архива в ожидании — такое же вмешательство, как смена настройки.
    let mut reason = if facts.gone
        || facts
            .archive_changed_at
            .is_some_and(|at| at > facts.job_created_at)
    {
        Some("session_unavailable")
    } else if facts.accepting {
        Some("accepting")
    } else if facts.finish_count.to_string() != finish {
        Some("turn_ended_again")
    } else if facts.newer_input {
        Some("newer_input")
    } else if facts.owner_stop {
        Some("owner_stop")
    } else if kind == ResumeKind::Login
        && (facts.run_outcome.as_deref() != Some("failed")
            || !crate::opencode_login::lost_login_provider(facts.model_requested.as_deref()))
    {
        // Ход, который не упал на входе OpenCode, не продолжается: отбор задания мог
        // устареть, а удачный или чужой ход не должен получить «владелец вошёл снова».
        Some("not_auth_failure")
    } else if !facts.current_generation
        || crate::rewinds::fenced(&mut *conn, facts.execution_id).await?
    {
        Some("execution_changed")
    } else if facts.execution_state != "running"
        && !(kind == ResumeKind::Login
            && matches!(
                facts.execution_state.as_str(),
                "failed" | "stopped" | "owner_lost"
            ))
    {
        // Остановленное отказом входа исполнение продолжение начинает заново; всё
        // остальное не в `running` — это чужое вмешательство.
        Some("execution_changed")
    } else if facts.queued || slot != RunSlot::Free {
        Some("queue_busy")
    } else if paused || held {
        Some("queue_held")
    } else {
        None
    };
    // Переключатель перечитывается при срабатывании: выключенный после постановки
    // задания останавливает и его.
    if reason.is_none() && kind == ResumeKind::Login {
        let attempt: Option<(String, bool)> =
            sqlx::query_as("select state,resume from machine_login_attempts where machine_id=$1")
                .bind(facts.machine_id)
                .fetch_optional(&mut *conn)
                .await?;
        // Продолжение относится к удачному входу: новая идущая попытка (вторая потеря)
        // отменяет задания прошлого `complete`.
        if !attempt.is_some_and(|(state, resume)| state == "complete" && resume) {
            reason = Some("resume_off");
        }
    }
    // Свой ход CLI без слота и без ввода: продолжение подождёт его конца.
    if reason.is_none() && executions::turn_in_progress(&mut *conn, target).await? {
        reason = Some("turn_in_progress");
    }
    // Удержания, которые диспетчер выводит из лимитов и настроек, в очереди не лежат:
    // проверяем их той же функцией, что и выдача.
    if reason.is_none()
        && (crate::delivery::dispatch::derived_reserve(&mut *conn, target)
            .await?
            .is_some()
            || crate::conversations::read_only_switch_blocked_in_tx(&mut *conn, target).await?)
    {
        reason = Some("queue_held");
    }
    if let Some(reason) = reason {
        return drop_in_tx(conn, target, job.id, reason, correlation_id).await;
    }
    // Явный переключатель владельца важнее общей настройки: общая про автоповтор после
    // временной ошибки API, а не про продолжение после входа.
    if kind == ResumeKind::Transient {
        sqlx::query(
            "insert into continuation_settings(owner_id,enabled,updated_at)
             values($1,true,'epoch'::timestamptz) on conflict do nothing",
        )
        .bind(facts.owner_id)
        .execute(&mut *conn)
        .await?;
        let setting: Option<(bool, DateTime<Utc>)> = sqlx::query_as(
            "select enabled,updated_at from continuation_settings where owner_id=$1 for share",
        )
        .bind(facts.owner_id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((enabled, updated_at)) = setting
            && (!enabled || updated_at > facts.job_created_at)
        {
            return drop_in_tx(conn, target, job.id, "disabled", correlation_id).await;
        }
    }
    match machine_state(&facts, registry) {
        Machine::Ready => {}
        Machine::Gone => {
            return drop_in_tx(conn, target, job.id, "machine_offline", correlation_id).await;
        }
        Machine::Unknown if payload.waits < MAX_WAITS => {
            // Задание уже взято этой транзакцией: счётчик ожиданий пишется в него же.
            sqlx::query(
                "update scheduled_jobs set payload=payload||jsonb_build_object('waits',$2::bigint)
                 where id=$1",
            )
            .bind(job.id)
            .bind(payload.waits + 1)
            .execute(&mut *conn)
            .await?;
            return Ok(JobOutcome::Retry {
                at: now + TimeDelta::seconds(WAIT_SECONDS),
                poll: false,
            });
        }
        Machine::Unknown => {
            return drop_in_tx(conn, target, job.id, "machine_unavailable", correlation_id).await;
        }
    }
    // Исполнение, остановленное отказом входа, начинается заново тем же путём, что
    // ручное «Продолжить»: сначала старт, затем ввод продолжения.
    if restarting {
        use crate::executions::ExecutionError;
        match crate::executions::start_held_for_login_in_tx(
            conn,
            facts.owner_id,
            target,
            correlation_id,
        )
        .await
        {
            Ok(_) => {
                // Старт оставил паузы как были: отказ входа снят, остальные причины — нет.
                if facts.pause_reasons.0.contains(&PauseReason::FatalError) {
                    let mut pauses = facts.pause_reasons.0.clone();
                    pauses.retain(|reason| *reason != PauseReason::FatalError);
                    sqlx::query("update queue_state set pause_reasons=$2 where conversation_id=$1")
                        .bind(target)
                        .bind(Json(&pauses))
                        .execute(&mut *conn)
                        .await?;
                }
            }
            // Строку пары провайдера держит другая транзакция: старт ничего не изменил,
            // задание повторяется, а не теряется.
            Err(ExecutionError::ProviderBusy) => {
                return Ok(JobOutcome::Retry {
                    at: now + TimeDelta::seconds(WAIT_SECONDS),
                    poll: false,
                });
            }
            Err(ExecutionError::AlreadyLive { .. }) => {}
            Err(ExecutionError::Db(error)) => return Err(SubmitError::Db(error)),
            Err(_) => {
                return drop_in_tx(conn, target, job.id, "execution_changed", correlation_id).await;
            }
        }
    }
    let category = kind.category(&payload);
    let text = kind.text(&category);
    let origin_kind = kind.origin_kind();
    let depth = super::access::current_depth(conn, target).await?;
    let origin = json!({
        "kind": origin_kind,
        "chain_depth": depth,
        "event": {
            "kind": origin_kind,
            "session_id": target,
            "detail": category,
        },
    });
    let submitted = submit_input_in_tx(
        conn,
        &SubmitInput {
            owner_id: facts.owner_id,
            conversation_id: target,
            idempotency_key: format!("{}:{run_id}", kind.idempotency_prefix()),
            content: vec![ContentBlock::Text { text }],
            received_at: now,
            correlation_id,
            origin: Some(origin),
        },
    )
    .await?;
    publish_in_tx(
        conn,
        &ContinuationView {
            session_id: target,
            state: "idle".into(),
            attempts: payload.attempt,
            category: Some(category),
            due_at: None,
            detail: Some("sent".into()),
        },
        correlation_id,
    )
    .await?;
    Ok(JobOutcome::Done(json!({
        "state": "sent",
        "attempt": payload.attempt,
        "input_id": submitted.input_id,
    })))
}

/// Проверка не прошла: задание закрывается с причиной, шапка чата узнаёт об этом.
async fn drop_in_tx(
    conn: &mut PgConnection,
    target: Uuid,
    job_id: Uuid,
    reason: &'static str,
    correlation_id: Uuid,
) -> Result<JobOutcome, SubmitError> {
    publish_current_in_tx(conn, target, reason, Some(job_id), correlation_id).await?;
    Ok(JobOutcome::Cancelled(reason))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_are_one_three_and_ten_minutes() {
        assert_eq!(PAUSES_MINUTES, [1, 3, 10]);
    }

    #[test]
    fn only_overloaded_and_server_error_are_retryable() {
        assert_eq!(RETRYABLE, ["overloaded", "server_error"]);
    }
}
