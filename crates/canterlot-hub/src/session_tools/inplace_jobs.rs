//! Инструменты `job_run`, `job_status`, `job_log`, `job_cancel` и `jobs_list`: команды оболочки
//! на машине с воркером. Логика задач живёт в `inplace_jobs`; здесь допуск, аргументы,
//! ожидание ответа и доступ только к задачам своего разговора.

use std::{collections::BTreeMap, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use tokio::time::Instant;
use uuid::Uuid;

use super::{Caller, ToolContext, ToolError, ToolErrorCode, parse_arguments, send, spawn};
use crate::{
    attachments::BlobStore,
    inplace_jobs::{
        self as jobs, Job, State,
        logs::{self, DEFAULT_READ_BYTES},
        place, spec,
    },
    session::{Availability, Registry},
};

const DEFAULT_TIMEOUT_MINUTES: i64 = 30;
const DEFAULT_WAIT_SECONDS: i64 = 20;
const MAX_WAIT_SECONDS: i64 = 60;
const MAX_ENV: usize = 32;
const MAX_ENV_VALUE: usize = 4096;
const MAX_SHELL_BYTES: usize = 64 * 1024;
const MAX_TITLE_CHARS: usize = 200;
const MAX_KEY_CHARS: usize = 128;
const POLL: Duration = Duration::from_millis(200);
pub const MAX_LIST: i64 = 50;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceArgs {
    repo: String,
    rev: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunArgs {
    /// Имя или идентификатор машины либо `"auto"`: размещение выбирает хаб (нужен `source`).
    machine: Option<String>,
    /// Нужен без `source`; с `source` каталог выбирает хаб.
    workdir: Option<String>,
    shell: String,
    title: Option<String>,
    timeout_minutes: Option<i64>,
    wait_seconds: Option<i64>,
    lease: Option<String>,
    env: Option<BTreeMap<String, String>>,
    idempotency_key: Option<String>,
    labels: Option<Vec<String>>,
    expected_minutes: Option<i64>,
    placement: Option<Vec<String>>,
    source: Option<SourceArgs>,
    outputs: Option<Vec<String>>,
}

const AUTO: &str = "auto";

impl RunArgs {
    fn is_auto(&self) -> bool {
        self.machine.as_deref() == Some(AUTO)
    }
}

/// Нормализованное намерение исполнения для повтора `job_run`. Наблюдение
/// (`wait_seconds`) и ключ сюда не входят: первый можно менять в повторе, второй — его
/// идентичность. Значения env хешируются, а не пишутся в новую колонку.
#[derive(Serialize)]
struct JobIntent {
    machine: Option<Uuid>,
    workdir: Option<String>,
    shell: String,
    title: Option<String>,
    timeout_seconds: i32,
    lease: String,
    env: BTreeMap<String, String>,
    labels: Vec<String>,
    expected_minutes: i32,
    placement: Vec<String>,
    source: Option<IntentSource>,
    outputs: Vec<String>,
    carrier_id: Option<Uuid>,
}

#[derive(Serialize)]
struct IntentSource {
    repo: String,
    rev: String,
}

fn job_intent_hash(
    caller: &Caller,
    args: &RunArgs,
    machine: Option<Uuid>,
) -> Result<Vec<u8>, ToolError> {
    let source = match &args.source {
        Some(source) => Some(
            spec::check_source(&source.repo, &source.rev)
                .map_err(|message| invalid(&format!("job_run: {message}")))?,
        ),
        None => None,
    };
    let has_source = source.is_some();
    let (labels, expected_minutes, placement, outputs) = if has_source {
        (
            spec::check_labels(args.labels.as_deref().unwrap_or_default()).map_err(invalid)?,
            spec::check_expected_minutes(args.expected_minutes).map_err(invalid)?,
            spec::check_placement(args.placement.as_deref()).map_err(invalid)?,
            spec::check_outputs(args.outputs.as_deref().unwrap_or_default()).map_err(invalid)?,
        )
    } else {
        (
            Vec::new(),
            i32::try_from(spec::DEFAULT_EXPECTED_MINUTES).unwrap_or(30),
            Vec::new(),
            Vec::new(),
        )
    };
    let timeout_seconds =
        i32::try_from(args.timeout_minutes.unwrap_or(DEFAULT_TIMEOUT_MINUTES) * 60).unwrap_or(1800);
    let lease = args.lease.clone().unwrap_or_else(|| "none".to_owned());
    let intent = JobIntent {
        machine,
        workdir: if has_source {
            None
        } else {
            args.workdir.clone()
        },
        shell: args.shell.clone(),
        title: args.title.clone(),
        timeout_seconds,
        lease,
        env: args.env.clone().unwrap_or_default(),
        labels,
        expected_minutes,
        placement,
        source: source.map(|source| IntentSource {
            repo: source.repo,
            rev: source.rev,
        }),
        outputs,
        carrier_id: has_source.then_some(caller.machine_id),
    };
    Ok(crate::idempotency::request_hash("job_run", &intent))
}

fn legacy_env(env: &Value) -> Option<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for item in env.as_array()? {
        let name = item.get("name")?.as_str()?;
        let value = item.get("value")?.as_str()?;
        if out.insert(name.to_owned(), value.to_owned()).is_some() {
            return None;
        }
    }
    Some(out)
}

/// Сверка строки до миграции 0247 по сохранённым полям. Исходный вид `machine` у старых
/// строк с исходниками не различим между `auto` и названной машиной, поэтому цель
/// сверяется по фактической привязке; новые строки сравниваются по хешу намерения.
fn legacy_intent_matches(
    job: &Job,
    caller: &Caller,
    args: &RunArgs,
    machine: Option<Uuid>,
    domain: &str,
) -> Result<bool, ToolError> {
    let source = match &args.source {
        Some(source) => Some(
            spec::check_source(&source.repo, &source.rev)
                .map_err(|message| invalid(&format!("job_run: {message}")))?,
        ),
        None => None,
    };
    let has_source = source.is_some();
    let (labels, expected_minutes, placement, outputs) = if has_source {
        (
            spec::check_labels(args.labels.as_deref().unwrap_or_default()).map_err(invalid)?,
            spec::check_expected_minutes(args.expected_minutes).map_err(invalid)?,
            spec::check_placement(args.placement.as_deref()).map_err(invalid)?,
            spec::check_outputs(args.outputs.as_deref().unwrap_or_default()).map_err(invalid)?,
        )
    } else {
        (
            Vec::new(),
            i32::try_from(spec::DEFAULT_EXPECTED_MINUTES).unwrap_or(30),
            Vec::new(),
            Vec::new(),
        )
    };
    let timeout_seconds =
        i32::try_from(args.timeout_minutes.unwrap_or(DEFAULT_TIMEOUT_MINUTES) * 60).unwrap_or(1800);
    let lease = args.lease.clone().unwrap_or_else(|| "none".to_owned());
    let env = args.env.clone().unwrap_or_default();
    let mut ok = job.shell == args.shell
        && job.title == args.title
        && job.timeout_seconds == timeout_seconds
        && job.lease == lease
        && legacy_env(&job.env).as_ref() == Some(&env);
    if !ok {
        return Ok(false);
    }
    if has_source {
        let source = source.expect("source checked above");
        ok &= job.source_repo.as_deref() == Some(source.repo.as_str())
            && job.source_rev.as_deref() == Some(source.rev.as_str())
            && job.source_domain.as_deref() == Some(domain)
            && job.carrier_id == Some(caller.machine_id)
            && job.labels == labels
            && job.expected_minutes == expected_minutes
            && job.placement == placement
            && job.outputs == outputs;
        if let Some(target) = machine {
            ok &= job.requested_machine_id.or(job.machine_id) == Some(target);
        } else {
            ok &= job.requested_machine_id.is_none();
        }
    } else {
        let Some(target) = machine else {
            return Ok(false);
        };
        let default_placement = spec::check_placement(None).map_err(invalid)?;
        ok &= job.source_repo.is_none()
            && job.source_rev.is_none()
            && job.source_domain.is_none()
            && job.workdir == args.workdir
            && job.machine_id == Some(target)
            && job.carrier_id.is_none()
            && job.labels.is_empty()
            && job.expected_minutes == i32::try_from(spec::DEFAULT_EXPECTED_MINUTES).unwrap_or(30)
            && job.placement == default_placement
            && job.outputs.is_empty();
    }
    Ok(ok)
}

fn replay_conflict() -> ToolError {
    ToolError::with_message(
        ToolErrorCode::InvalidArguments,
        "job_run: retry has different execution arguments or is no longer visible; use a new call",
    )
}

/// Повтор по вызову или ключу: ищет строки этого владельца и разговора без фильтра домена,
/// чтобы конфликт старого домена не стал новой задачей. Возвращает строку только при
/// нынешней видимости и совпадении намерения; иначе отказ без итога.
async fn resolve_replay(
    conn: &mut PgConnection,
    caller: &Caller,
    facts: &jobs::CallerFacts,
    args: &RunArgs,
    machine: Option<Uuid>,
    intent_sha: &[u8],
) -> Result<Option<Job>, ToolError> {
    let key = args.idempotency_key.as_deref();
    let rows: Vec<Job> = sqlx::query_as(
        "select * from jobs
         where owner_id=$1 and conversation_id=$2
           and (call_id=$3 or ($4::text is not null and idempotency_key=$4))
         order by created_at, id",
    )
    .bind(caller.owner_id)
    .bind(caller.conversation_id)
    .bind(caller.call_id)
    .bind(key)
    .fetch_all(&mut *conn)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut candidate: Option<Job> = None;
    for row in rows {
        if let Some(first) = &candidate {
            if first.id != row.id {
                return Err(replay_conflict());
            }
            continue;
        }
        if let Some(requested) = key
            && row.idempotency_key.as_deref() != Some(requested)
        {
            return Err(replay_conflict());
        }
        let Some(domain) = facts.memory_domain.as_deref() else {
            return Err(replay_conflict());
        };
        if row.domain != domain {
            return Err(replay_conflict());
        }
        let visible: bool = sqlx::query_scalar(
            "select exists(select 1 from conversations
              where id=$1 and owner_id=$2 and trashed_at is null and memory_domain=$3)",
        )
        .bind(caller.conversation_id)
        .bind(caller.owner_id)
        .bind(domain)
        .fetch_one(&mut *conn)
        .await?;
        if !visible {
            return Err(replay_conflict());
        }
        let matches = match row.request_intent_sha256.as_deref() {
            Some(stored) => stored == intent_sha,
            None => legacy_intent_matches(&row, caller, args, machine, domain)?,
        };
        if !matches {
            return Err(replay_conflict());
        }
        candidate = Some(row);
    }
    Ok(candidate)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdArgs {
    job_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogArgs {
    job_id: Uuid,
    offset: Option<i64>,
    limit: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    machine: Option<String>,
    state: Option<String>,
    limit: Option<i64>,
}

fn invalid(message: &str) -> ToolError {
    ToolError::with_message(ToolErrorCode::InvalidArguments, message.to_owned())
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 64
}

fn check_run(args: &RunArgs) -> Result<(), ToolError> {
    // Хаб размещает только задачи с исходниками: без них нечего готовить на выбранной машине.
    if args.is_auto() && args.source.is_none() {
        return Err(ToolError::new(ToolErrorCode::SourceRequired));
    }
    match (&args.workdir, &args.source) {
        (Some(workdir), _) if !workdir.starts_with('/') || workdir.contains('\0') => {
            return Err(invalid("job_run: workdir must be an absolute path"));
        }
        (None, None) => {
            return Err(invalid("job_run: workdir is required without source"));
        }
        _ => {}
    }
    if let Some(source) = &args.source {
        spec::check_source(&source.repo, &source.rev)
            .map_err(|message| invalid(&format!("job_run: {message}")))?;
    }
    if args.source.is_none()
        && (args.outputs.is_some()
            || args.labels.is_some()
            || args.placement.is_some()
            || args.expected_minutes.is_some())
    {
        return Err(invalid(
            "job_run: outputs, labels, placement and expected_minutes need source",
        ));
    }
    spec::check_outputs(args.outputs.as_deref().unwrap_or_default())
        .map_err(|message| invalid(&format!("job_run: {message}")))?;
    spec::check_labels(args.labels.as_deref().unwrap_or_default())
        .map_err(|message| invalid(&format!("job_run: {message}")))?;
    spec::check_placement(args.placement.as_deref())
        .map_err(|message| invalid(&format!("job_run: {message}")))?;
    spec::check_expected_minutes(args.expected_minutes)
        .map_err(|message| invalid(&format!("job_run: {message}")))?;
    if args.shell.trim().is_empty() || args.shell.len() > MAX_SHELL_BYTES {
        return Err(invalid(
            "job_run: shell must be a non-empty command up to 64 KiB",
        ));
    }
    if args.shell.contains('\0') {
        return Err(invalid("job_run: shell must not contain NUL"));
    }
    if args
        .title
        .as_deref()
        .is_some_and(|title| title.chars().count() > MAX_TITLE_CHARS)
    {
        return Err(invalid("job_run: title is longer than 200 characters"));
    }
    if args
        .idempotency_key
        .as_deref()
        .is_some_and(|key| key.is_empty() || key.chars().count() > MAX_KEY_CHARS)
    {
        return Err(invalid(
            "job_run: idempotency_key must be 1..128 characters",
        ));
    }
    if args
        .timeout_minutes
        .is_some_and(|minutes| !(1..=1440).contains(&minutes))
    {
        return Err(invalid("job_run: timeout_minutes must be 1..1440"));
    }
    if args
        .wait_seconds
        .is_some_and(|seconds| !(0..=MAX_WAIT_SECONDS).contains(&seconds))
    {
        return Err(invalid("job_run: wait_seconds must be 0..60"));
    }
    if args
        .lease
        .as_deref()
        .is_some_and(|lease| !matches!(lease, "none" | "build" | "gate"))
    {
        return Err(invalid("job_run: lease is none, build or gate"));
    }
    if let Some(env) = &args.env {
        if env.len() > MAX_ENV {
            return Err(invalid("job_run: at most 32 env pairs"));
        }
        for (name, value) in env {
            if !valid_env_name(name) || value.len() > MAX_ENV_VALUE || value.contains('\0') {
                return Err(invalid("job_run: invalid env pair"));
            }
        }
    }
    Ok(())
}

/// Оборванный вызов: итог должен уйти сообщением, а не пропасть. Страж снимается, когда вызов
/// сам решил, как доставить итог.
struct DeliveryGuard {
    pool: PgPool,
    job_id: Uuid,
    armed: bool,
}

impl Drop for DeliveryGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (pool, id) = (self.pool.clone(), self.job_id);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let result: Result<(), sqlx::Error> = crate::db::in_tx(&pool, move |conn| {
                    Box::pin(async move { jobs::fallback_to_message_in_tx(conn, id).await })
                })
                .await;
                if result.is_err() {
                    tracing::warn!(kind = "job_delivery_fallback", job_id = %id, "dropped job_run call could not switch to a message");
                }
            });
        }
    }
}

/// Что решил ждущий вызов.
enum Settled {
    Inline(Job),
    /// Итог отправлен или будет отправлен сообщением.
    Message(Job),
    Pending,
    /// Срок ожидания вышел: итог пойдёт сообщением.
    Expired(Job),
}

async fn settle(
    pool: &PgPool,
    caller: &Caller,
    id: Uuid,
    deadline: Instant,
) -> Result<Settled, ToolError> {
    let mut tx = crate::db::begin(pool).await?;
    let conversation: Option<Option<Uuid>> =
        sqlx::query_scalar("select conversation_id from jobs where id=$1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(conversation) = conversation else {
        return Err(ToolError::new(ToolErrorCode::JobNotFound));
    };
    if let Some(conversation) = conversation {
        jobs::lock_admission(&mut tx, &[conversation]).await?;
    }
    let Some(job) = jobs::lock_row(&mut tx, id).await? else {
        return Err(ToolError::new(ToolErrorCode::JobNotFound));
    };
    // Те же правила видимости, что у чтений: разговор, сменивший домен после заявки, не
    // получает ни итога в ответе, ни сообщения. Итог не берётся внутрь вызова.
    let visible: bool = sqlx::query_scalar(
        "select exists(select 1 from conversations
          where id=$1 and owner_id=$2 and memory_domain=$3)",
    )
    .bind(caller.conversation_id)
    .bind(caller.owner_id)
    .bind(&job.domain)
    .fetch_one(&mut *tx)
    .await?;
    if !visible || job.conversation_id != Some(caller.conversation_id) {
        jobs::fallback_to_message_in_tx(&mut tx, id).await?;
        tx.commit().await?;
        return Err(ToolError::new(ToolErrorCode::JobNotFound));
    }
    // Срок проверяется под замком строки после всех ожиданий: включительно, чтобы
    // итог на самой границе уже не забирался внутрь вызова.
    let expired = Instant::now() >= deadline;
    let settled = if job.is_terminal() {
        if job.delivery.is_some() {
            Settled::Message(job)
        } else if expired {
            jobs::fallback_to_message_in_tx(&mut tx, id).await?;
            Settled::Message(job)
        } else if jobs::claim_inline_in_tx(&mut tx, id).await? {
            Settled::Inline(job)
        } else {
            Settled::Message(job)
        }
    } else if expired {
        jobs::fallback_to_message_in_tx(&mut tx, id).await?;
        Settled::Expired(job)
    } else {
        Settled::Pending
    };
    tx.commit().await?;
    Ok(settled)
}

fn refusal(error: jobs::Refusal) -> ToolError {
    let code = error.code();
    match error {
        jobs::Refusal::ModeTooNarrow => ToolError::with_message(
            code,
            "job_run needs bypass permission mode in the calling session",
        ),
        _ => ToolError::new(code),
    }
}

fn machine_offline(registry: &Registry, job: &Job) -> bool {
    !job.is_terminal()
        && !matches!(
            job.state(),
            State::WaitingRunner | State::Staging | State::Queued | State::RetryPending
        )
        && job
            .machine_id
            .is_some_and(|machine| registry.availability(machine) != Availability::Available)
}

/// Видимость задачи: свой разговор и тот же домен, что при заявке. Чужая и несуществующая
/// неотличимы.
async fn visible(conn: &mut PgConnection, caller: &Caller, id: Uuid) -> Result<Job, ToolError> {
    let job: Option<Job> = sqlx::query_as(
        "select j.* from jobs j join conversations c on c.id=j.conversation_id
         where j.id=$1 and j.owner_id=$2 and j.conversation_id=$3 and c.memory_domain=j.domain",
    )
    .bind(id)
    .bind(caller.owner_id)
    .bind(caller.conversation_id)
    .fetch_optional(conn)
    .await?;
    job.ok_or_else(|| ToolError::new(ToolErrorCode::JobNotFound))
}

async fn answer(
    context: &ToolContext,
    conn: &mut PgConnection,
    job: &Job,
) -> Result<Value, ToolError> {
    let machine = jobs::job_machine_name(conn, job).await?;
    let mut value = if job.is_terminal() {
        jobs::result_json(job, &machine)
    } else {
        jobs::state_json(job, &machine)
    };
    if machine_offline(&context.registry, job) {
        value["machine_offline"] = json!(true);
    }
    if let Some(late) = &job.late_report {
        value["late_report"] = late.clone();
    }
    Ok(value)
}

pub async fn run(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: RunArgs = parse_arguments("job_run", arguments)?;
    check_run(&args)?;
    let wait = args.wait_seconds.unwrap_or(DEFAULT_WAIT_SECONDS);
    let mut tx = crate::db::begin(&context.pool).await?;
    send::lock_sender(&mut tx, caller.conversation_id).await?;
    let facts = jobs::caller_facts(&mut tx, caller.conversation_id)
        .await?
        .ok_or_else(|| ToolError::new(ToolErrorCode::SessionNotFound))?;
    // Названная машина (не `auto`) разрешается до повтора: смена цели — конфликт намерения.
    let named_target = if args.is_auto() {
        None
    } else {
        Some(
            spawn::resolve_machine(&mut tx, caller, args.machine.as_deref())
                .await?
                .unwrap_or(caller.machine_id),
        )
    };
    let intent_sha = job_intent_hash(caller, &args, named_target)?;
    if let Some(job) =
        resolve_replay(&mut tx, caller, &facts, &args, named_target, &intent_sha).await?
    {
        // Повтор только читает: доставку выбирает прежний ждущий вызов, его страж или подбор.
        // Если он умер вместе со своим ответом, итог придёт сообщением или через `jobs_list`.
        let value = answer(context, &mut tx, &job).await?;
        tx.commit().await?;
        return Ok(value);
    }
    if args.source.is_some() {
        return run_source(context, caller, args, named_target, intent_sha, tx, wait).await;
    }
    let workdir = args.workdir.clone().unwrap_or_default();
    let machine_id = named_target.unwrap_or(caller.machine_id);
    let remote = machine_id != facts.machine_id;
    if remote {
        // Владелец раньше строки машины: тот же порядок, что у запуска удалённого делегата.
        crate::conversations::lock_owner(&mut tx, caller.owner_id).await?;
    }
    // Замок задач машины раньше любой записи и счётчика событий: итог и отмена идут в том же
    // порядке, поэтому заявка и итог одной машины не замыкают цикл.
    jobs::lock_machine(&mut tx, machine_id).await?;
    // Допуск заказчика держится до фиксации и читается заново под замком: ни смена режима,
    // ни смена домена не проскочит между проверкой и стартом команды.
    jobs::lock_dispatch_admissions(&mut tx, machine_id, &[caller.conversation_id]).await?;
    let facts = jobs::caller_facts(&mut tx, caller.conversation_id)
        .await?
        .ok_or_else(|| ToolError::new(ToolErrorCode::SessionNotFound))?;
    jobs::admit(&mut tx, &facts, machine_id, &workdir)
        .await
        .map_err(refusal)?;
    let capabilities: Option<Vec<String>> =
        sqlx::query_scalar("select capabilities from machines where id=$1 and owner_id=$2")
            .bind(machine_id)
            .bind(caller.owner_id)
            .fetch_optional(&mut *tx)
            .await?;
    let capable = capabilities.is_some_and(|list| {
        list.iter()
            .any(|capability| capability == crate::session::CAPABILITY_JOBS_INPLACE_V1)
    });
    if !capable {
        return Err(ToolError::new(ToolErrorCode::CapabilityMissing));
    }
    // Удалённая задача запоминает поколение допуска машины: выключение до диспетчеризации
    // закроет её, даже если выключатель потом включат снова. Строка машины уже прочитана
    // `for share` в `admit`.
    let admission_generation: Option<i64> = if remote {
        sqlx::query_scalar("select remote_admission_generation from machines where id=$1")
            .bind(machine_id)
            .fetch_optional(&mut *tx)
            .await?
    } else {
        None
    };
    let id = Uuid::now_v7();
    // Страж встаёт до фиксации: вызов, оборванный внутри `commit`, не оставит задачу без
    // доставки. Если заявка не зафиксирована, строки нет и страж ничего не делает.
    let guard = DeliveryGuard {
        pool: context.pool.clone(),
        job_id: id,
        armed: wait > 0,
    };
    let env: Vec<Value> = args
        .env
        .iter()
        .flatten()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect();
    let inserted = sqlx::query(
        "insert into jobs (id, owner_id, conversation_id, domain, machine_id, remote, workdir,
                           shell, env, title, timeout_seconds, lease, call_id, idempotency_key,
                           delivery, waiter_instance, waiter_deadline, admission_generation,
                           request_intent_sha256)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,
                 case when $16::uuid is null then null
                      else clock_timestamp() + make_interval(secs => $17) end,
                 $18,$19)
         on conflict do nothing",
    )
    .bind(id)
    .bind(caller.owner_id)
    .bind(caller.conversation_id)
    .bind(facts.memory_domain.as_deref().unwrap_or_default())
    .bind(machine_id)
    .bind(remote)
    .bind(&workdir)
    .bind(&args.shell)
    .bind(json!(env))
    .bind(args.title.as_deref())
    .bind(
        i32::try_from(args.timeout_minutes.unwrap_or(DEFAULT_TIMEOUT_MINUTES) * 60).unwrap_or(1800),
    )
    .bind(args.lease.as_deref().unwrap_or("none"))
    .bind(caller.call_id)
    .bind(args.idempotency_key.as_deref())
    // Без ожидания итог может прийти только сообщением.
    .bind((wait == 0).then_some("message"))
    // Ждущий вызов живёт в этом экземпляре хаба до срока; срок уточняется после фиксации.
    .bind((wait > 0).then(jobs::hub_instance))
    .bind((wait + jobs::WAITER_SLACK_SECONDS) as f64)
    .bind(admission_generation)
    .bind(intent_sha.as_slice())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        // Гонка повторов с тем же ключом или вызовом: отвечает та же проверка намерения.
        let job = resolve_replay(&mut tx, caller, &facts, &args, named_target, &intent_sha)
            .await?
            .ok_or_else(replay_conflict)?;
        let value = answer(context, &mut tx, &job).await?;
        tx.commit().await?;
        return Ok(value);
    }
    let created = jobs::load(&mut tx, id).await?.expect("job row inserted");
    jobs::emit_changed(&mut tx, &created, caller.call_id).await?;
    jobs::dispatch_machine_in_tx(&mut tx, machine_id, caller.call_id).await?;
    tx.commit().await?;
    let deadline =
        (wait > 0).then(|| Instant::now() + Duration::from_secs(u64::try_from(wait).unwrap_or(20)));
    await_result(context, caller, id, wait, deadline, guard).await
}

/// После фиксации заявки: срок ожидания, ответ и ожидание итога. Страж снимается, когда вызов
/// сам решил, как доставить итог.
async fn await_result(
    context: &ToolContext,
    caller: &Caller,
    id: Uuid,
    wait: i64,
    deadline: Option<Instant>,
    mut guard: DeliveryGuard,
) -> Result<Value, ToolError> {
    let mut conn = context.pool.acquire().await?;
    if wait > 0 {
        // Срок подбора (со запасом) пересчитывается от фиксации заявки, а не от вставки строки:
        // долгая заявка не сокращает ожидание. Решение о доставке живого вызова идёт по
        // отдельному монотонному сроку ниже без запаса.
        sqlx::query(
            "update jobs set waiter_deadline=clock_timestamp() + make_interval(secs => $2)
             where id=$1 and delivery is null and waiter_instance=$3",
        )
        .bind(id)
        .bind((wait + jobs::WAITER_SLACK_SECONDS) as f64)
        .bind(jobs::hub_instance())
        .execute(&mut *conn)
        .await?;
    }
    if wait == 0 {
        let job = jobs::load(&mut conn, id).await?.expect("job row exists");
        let machine = jobs::job_machine_name(&mut conn, &job).await?;
        return Ok(jobs::state_json(&job, &machine));
    }
    drop(conn);
    let deadline = deadline.expect("a waiter with a positive wait has a deadline");
    loop {
        match settle(&context.pool, caller, id, deadline).await? {
            Settled::Inline(job) => {
                guard.armed = false;
                let machine = named(context, &job).await?;
                return Ok(jobs::result_json(&job, &machine));
            }
            Settled::Message(job) | Settled::Expired(job) => {
                guard.armed = false;
                let machine = named(context, &job).await?;
                return Ok(jobs::state_json(&job, &machine));
            }
            Settled::Pending => {}
        }
        let left = deadline.saturating_duration_since(Instant::now());
        tokio::select! {
            _ = tokio::time::sleep(POLL.min(left)) => {}
            _ = context.shutdown.cancelled() => {
                // Хаб останавливается: страж остаётся взведённым, итог уйдёт сообщением.
                return Err(ToolError::with_message(
                    ToolErrorCode::Internal,
                    "The hub is shutting down; the result will arrive as a message",
                ));
            }
        }
    }
}

async fn named(context: &ToolContext, job: &Job) -> Result<String, ToolError> {
    let mut conn = context.pool.acquire().await?;
    Ok(jobs::job_machine_name(&mut conn, job).await?)
}

fn carrier_refusal() -> ToolError {
    ToolError::with_message(
        ToolErrorCode::CapabilityMissing,
        "job_run with source needs the calling machine to be a carrier with runners_v1",
    )
}

/// Заявка с исходниками (`source`): названная машина или размещение хабом (`machine: "auto"`).
/// Несущая задачи — машина заказчика. Домен исходников обязан совпасть с доменом заказчика
/// (`domain_mismatch`), режим проверяется как у любой задачи. Транзакция уже открыта, замок
/// отправителя взят.
async fn run_source(
    context: &ToolContext,
    caller: &Caller,
    args: RunArgs,
    named_target: Option<Uuid>,
    intent_sha: Vec<u8>,
    mut tx: sqlx::Transaction<'static, sqlx::Postgres>,
    wait: i64,
) -> Result<Value, ToolError> {
    let source = args
        .source
        .as_ref()
        .map(|source| spec::check_source(&source.repo, &source.rev))
        .transpose()
        .map_err(|message| invalid(&format!("job_run: {message}")))?
        .expect("source checked by the caller");
    let outputs =
        spec::check_outputs(args.outputs.as_deref().unwrap_or_default()).map_err(invalid)?;
    let labels = spec::check_labels(args.labels.as_deref().unwrap_or_default()).map_err(invalid)?;
    let placement = spec::check_placement(args.placement.as_deref()).map_err(invalid)?;
    let expected_minutes = spec::check_expected_minutes(args.expected_minutes).map_err(invalid)?;
    let carrier = caller.machine_id;
    // Названная машина (не `auto`) уже разрешена до повтора.
    if let Some(target) = named_target {
        if target != carrier {
            crate::conversations::lock_owner(&mut tx, caller.owner_id).await?;
        }
        jobs::lock_machine(&mut tx, target).await?;
    } else {
        // `auto`: расстановка возьмёт замки несущей и раннеров, а диспетчер машины берёт замок
        // машины раньше допуска заказчика. Тот же порядок и здесь: машины, потом допуск.
        place::lock_candidates(&mut tx, carrier).await?;
    }
    jobs::lock_admission(&mut tx, &[caller.conversation_id]).await?;
    let facts = jobs::caller_facts(&mut tx, caller.conversation_id)
        .await?
        .ok_or_else(|| ToolError::new(ToolErrorCode::SessionNotFound))?;
    jobs::admit_mode(&facts).map_err(refusal)?;
    // Домен: путь исходников на машине заказчика должен принадлежать домену заказчика.
    let Some(domain) = facts.memory_domain.as_deref() else {
        return Err(ToolError::new(ToolErrorCode::DomainMismatch));
    };
    let path = crate::memory::path_domain(&mut tx, carrier, &source.repo)
        .await
        .map_err(|_| ToolError::new(ToolErrorCode::DomainMismatch))?;
    if path.map(crate::memory::MemoryDomain::as_str) != Some(domain) {
        return Err(ToolError::new(ToolErrorCode::DomainMismatch));
    }
    let carrier_ok: bool = sqlx::query_scalar(
        "select coalesce((select role = 'worker' and is_carrier from machines
                           where id = $1 and owner_id = $2), false)",
    )
    .bind(carrier)
    .bind(caller.owner_id)
    .fetch_one(&mut *tx)
    .await?;
    if !carrier_ok {
        return Err(carrier_refusal());
    }
    match named_target {
        Some(target) if target != carrier => {
            let child: bool = sqlx::query_scalar(
                "select coalesce((select role = 'runner' and parent_machine_id = $1
                                    from machines where id = $2), false)",
            )
            .bind(carrier)
            .bind(target)
            .fetch_one(&mut *tx)
            .await?;
            if !child {
                return Err(ToolError::new(ToolErrorCode::NoRunnerCanSatisfy));
            }
            if !crate::machines::accepts_remote_work_for_share(&mut tx, target).await? {
                return Err(ToolError::new(ToolErrorCode::RemoteWorkDisabled));
            }
        }
        Some(_) => {
            // Сама несущая: её рабочий каталог остаётся в домене исходников или отказ.
            if !place::carrier_workdir_in_domain(&mut tx, carrier, &source.repo, domain).await? {
                return Err(ToolError::new(ToolErrorCode::DomainMismatch));
            }
        }
        None => {
            let cloud_labels = context
                .cloud
                .as_ref()
                .map(|cloud| cloud.config().labels.as_slice());
            if !place::satisfiable(
                &mut tx,
                carrier,
                &labels,
                &placement,
                &source.repo,
                domain,
                cloud_labels,
            )
            .await?
            {
                return Err(ToolError::new(ToolErrorCode::NoRunnerCanSatisfy));
            }
        }
    }
    if let Some(target) = named_target {
        // Имя не отменяет требования к машине: метки задачи должны быть и у названной.
        if !place::machine_has_labels(&mut tx, target, &labels).await? {
            return Err(ToolError::new(ToolErrorCode::NoRunnerCanSatisfy));
        }
        let capable: Option<Vec<String>> =
            sqlx::query_scalar("select capabilities from machines where id=$1 and owner_id=$2")
                .bind(target)
                .bind(caller.owner_id)
                .fetch_optional(&mut *tx)
                .await?;
        if !capable.is_some_and(|list| {
            list.iter()
                .any(|capability| capability == crate::session::CAPABILITY_JOBS_INPLACE_V1)
        }) {
            return Err(ToolError::new(ToolErrorCode::CapabilityMissing));
        }
    }
    let id = Uuid::now_v7();
    let guard = DeliveryGuard {
        pool: context.pool.clone(),
        job_id: id,
        armed: wait > 0,
    };
    let env: Vec<Value> = args
        .env
        .iter()
        .flatten()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect();
    let new = spec::NewRunnerJob {
        id,
        owner_id: caller.owner_id,
        conversation_id: Some(caller.conversation_id),
        domain: domain.to_owned(),
        carrier_id: carrier,
        shell: args.shell.clone(),
        env: json!(env),
        title: args.title.clone(),
        timeout_seconds: i32::try_from(
            args.timeout_minutes.unwrap_or(DEFAULT_TIMEOUT_MINUTES) * 60,
        )
        .unwrap_or(1800),
        lease: args.lease.clone().unwrap_or_else(|| "none".to_owned()),
        labels,
        expected_minutes,
        placement,
        source: spec::Source {
            repo: source.repo.clone(),
            rev: source.rev.clone(),
        },
        source_domain: domain.to_owned(),
        outputs,
        owner_job: false,
        call_id: Some(caller.call_id),
        idempotency_key: args.idempotency_key.clone(),
        request_intent_sha256: Some(intent_sha.clone()),
        delivery: (wait == 0).then_some("message"),
        waiter_instance: (wait > 0).then(jobs::hub_instance),
        waiter_seconds: (wait + jobs::WAITER_SLACK_SECONDS) as f64,
    };
    if !spec::insert_runner_job(&mut tx, &new).await? {
        let job = resolve_replay(&mut tx, caller, &facts, &args, named_target, &intent_sha)
            .await?
            .ok_or_else(replay_conflict)?;
        let value = answer(context, &mut tx, &job).await?;
        tx.commit().await?;
        return Ok(value);
    }
    let created = jobs::load(&mut tx, id).await?.expect("job row inserted");
    jobs::emit_changed(&mut tx, &created, caller.call_id).await?;
    match named_target {
        Some(target) => {
            place::bind_explicit_in_tx(&mut tx, &created, carrier, target, caller.call_id).await?;
        }
        None => {
            place::place_waiting_in_tx(&mut tx, &context.registry, carrier, caller.call_id).await?;
        }
    }
    tx.commit().await?;
    let deadline =
        (wait > 0).then(|| Instant::now() + Duration::from_secs(u64::try_from(wait).unwrap_or(20)));
    await_result(context, caller, id, wait, deadline, guard).await
}

pub async fn status(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: IdArgs = parse_arguments("job_status", arguments)?;
    let mut conn = context.pool.acquire().await?;
    let job = visible(&mut conn, caller, args.job_id).await?;
    answer(context, &mut conn, &job).await
}

pub async fn log(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
    store: Option<&dyn BlobStore>,
) -> Result<Value, ToolError> {
    let args: LogArgs = parse_arguments("job_log", arguments)?;
    if args.offset.is_some_and(|offset| offset < 0)
        || args
            .limit
            .is_some_and(|limit| !(1..=logs::MAX_READ_BYTES as i64).contains(&limit))
    {
        return Err(invalid("job_log: offset >= 0 and limit 1..65536"));
    }
    let mut conn = context.pool.acquire().await?;
    let job = visible(&mut conn, caller, args.job_id).await?;
    let limit = args
        .limit
        .map_or(DEFAULT_READ_BYTES, |limit| limit as usize);
    let offset = args.offset.map(|offset| offset as u64);
    let slice = match store {
        Some(store) => logs::read(store, &job, offset, limit).await,
        None => logs::read_tail(&job, offset, limit),
    }
    .map_err(|error| {
        tracing::warn!(kind = "job_log_read", error = %error.kind(), "job log read failed");
        ToolError::new(ToolErrorCode::Internal)
    })?;
    Ok(json!({
        "job_id": job.id,
        "state": job.state,
        "source": slice.source,
        "offset": slice.offset,
        "next_offset": slice.next_offset,
        "total_bytes": slice.total_bytes,
        "eof": slice.eof,
        "text": slice.text,
        "note": slice.note,
    }))
}

pub async fn cancel(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: IdArgs = parse_arguments("job_cancel", arguments)?;
    let mut tx = crate::db::begin(&context.pool).await?;
    visible(&mut tx, caller, args.job_id).await?;
    let job = jobs::cancel_in_tx(&mut tx, args.job_id, "canceled_by_caller", caller.call_id)
        .await?
        .ok_or_else(|| ToolError::new(ToolErrorCode::JobNotFound))?;
    let value = answer(context, &mut tx, &job).await?;
    tx.commit().await?;
    Ok(value)
}

pub async fn list(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let args: ListArgs = parse_arguments("jobs_list", arguments)?;
    let limit = args.limit.unwrap_or(20);
    if !(1..=MAX_LIST).contains(&limit) {
        return Err(invalid("jobs_list: limit is 1..50"));
    }
    if args
        .state
        .as_deref()
        .is_some_and(|state| State::parse(state).is_none())
    {
        return Err(invalid("jobs_list: unknown state"));
    }
    let mut conn = context.pool.acquire().await?;
    let machine = spawn::resolve_machine(&mut conn, caller, args.machine.as_deref()).await?;
    // Без аргумента `machine` — все машины заказчика; своя машина названа явно тоже ограничивает.
    let machine_filter = match (&args.machine, machine) {
        (Some(_), Some(id)) => Some(id),
        (Some(_), None) => Some(caller.machine_id),
        _ => None,
    };
    let rows: Vec<Job> = sqlx::query_as(
        "select j.* from jobs j join conversations c on c.id=j.conversation_id
         where j.owner_id=$1 and j.conversation_id=$2 and c.memory_domain=j.domain
           and ($3::uuid is null or j.machine_id=$3)
           and ($4::text is null or j.state=$4)
         order by j.created_at desc, j.id desc limit $5",
    )
    .bind(caller.owner_id)
    .bind(caller.conversation_id)
    .bind(machine_filter)
    .bind(args.state.as_deref())
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for job in &rows {
        let name = jobs::job_machine_name(&mut conn, job).await?;
        out.push(json!({
            "job_id": job.id,
            "state": job.state,
            "machine": job.machine_id.map(|_| name),
            "title": job.title,
            "shell": job.shell.chars().take(120).collect::<String>(),
            "exit_code": job.exit_code,
            "duration_ms": job.duration_ms,
            "created_at": job.created_at,
            "machine_offline": machine_offline(&context.registry, job),
            "result_error": job.result_close_reason,
        }));
    }
    Ok(json!({"jobs": out, "count": out.len()}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

/// `runners_list`: раннеры несущей вызывающей машины и она сама (`local`). Только чтение.
/// Окна облака и остаток бюджета (этап C) добавляются в каждую запись и в корень ответа рядом
/// с `runners`; пока их нет, поля не выдаются.
pub async fn runners(
    context: &ToolContext,
    caller: &Caller,
    arguments: Value,
) -> Result<Value, ToolError> {
    let NoArgs {} = parse_arguments("runners_list", arguments)?;
    let mut conn = context.pool.acquire().await?;
    let now = chrono::Utc::now();
    let carrier = caller.machine_id;
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        name: String,
        role: String,
        rank: i32,
        labels: Vec<String>,
        accepts_remote_work: bool,
        is_carrier: bool,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "select m.id, m.name, m.role, m.rank, m.labels, m.accepts_remote_work, m.is_carrier
         from machines m
         where m.owner_id = $2 and (m.id = $1
            or (m.parent_machine_id = $1 and m.role = 'runner'
                and exists(select 1 from machine_credentials c
                            where c.machine_id = m.id and c.revoked_at is null)))
         order by (m.id = $1) desc, m.rank desc, m.name, m.id",
    )
    .bind(carrier)
    .bind(caller.owner_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let local = row.id == carrier;
        let (availability, observed_at) = if local {
            let online = context.registry.availability(row.id) != Availability::Unavailable;
            (if online { "online" } else { "offline" }.to_owned(), None)
        } else {
            let (availability, observed_at) =
                crate::machines::runner_availability_of(&mut conn, &context.registry, row.id, now)
                    .await?;
            (availability.as_str().to_owned(), observed_at)
        };
        let used = jobs::occupied_in_tx(&mut conn, row.id).await?;
        let max = jobs::max_running_in_tx(&mut conn, row.id).await?;
        let (queued, running): (i64, i64) = sqlx::query_as(
            "select count(*) filter (where state = 'queued'),
                    count(*) filter (where state in ('dispatched','waiting_lease','running'))
             from jobs where machine_id = $1",
        )
        .bind(row.id)
        .fetch_one(&mut *conn)
        .await?;
        out.push(json!({
            "name": row.name,
            "role": if local { "local" } else { row.role.as_str() },
            "availability": availability,
            "observation_age_seconds": observed_at.map(|at| (now - at).num_seconds().max(0)),
            "rank": if local { 0 } else { row.rank },
            "labels": row.labels,
            "paused": !local && !row.accepts_remote_work,
            "carrier": local && row.is_carrier,
            "slots_used": used,
            "slots_max": max,
            "queued": queued,
            "running": running,
        }));
    }
    let waiting: i64 = sqlx::query_scalar(
        "select count(*) from jobs where carrier_id = $1 and state = 'waiting_runner'",
    )
    .bind(carrier)
    .fetch_one(&mut *conn)
    .await?;
    // Облачные окна и остаток бюджета: то же чтение, что у HTTP владельца.
    let windows: Vec<serde_json::Value> = crate::cloud::windows::live(&mut conn)
        .await?
        .iter()
        .map(|window| {
            let view = crate::cloud::windows::view(window, now);
            json!({
                "id": view.id,
                "state": view.state,
                "trigger": view.trigger,
                "uptime_seconds": (now - view.created_at).num_seconds().max(0),
                "hard_cap_at": view.hard_cap_at,
                "reservation_kopecks": view.reservation_kopecks,
                "cost_so_far_kopecks": view.cost_so_far_kopecks,
            })
        })
        .collect();
    let (monthly, _, _): (i64, bool, Option<String>) =
        crate::cloud::budget::settings(&mut conn).await?;
    let remaining = crate::cloud::budget::remaining_in_month(&mut conn).await?;
    Ok(json!({
        "runners": out,
        "count": out.len(),
        "waiting_runner_jobs": waiting,
        "cloud_windows": windows,
        "budget_monthly_kopecks": monthly,
        "budget_remaining_kopecks": remaining,
    }))
}
