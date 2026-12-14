use crate::blocks::ExecutionRef;
use canterlot_proto::worker::v1::{GitFacts, RunFinished};
use chrono::{DateTime, Utc};
use prost::Message;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

const MAX_GIT_COMMITS: usize = 50;
const MAX_GIT_FILES: usize = 200;
const MAX_GIT_SUBJECT_BYTES: usize = 256;
const MAX_GIT_PATH_BYTES: usize = 1024;
const MAX_GIT_BYTES: usize = 32 * 1024;
/// Веток в пробе слияния: столько хаб и просит (`reminders::plan::MAX_MERGE_BRANCHES`).
const MAX_GIT_MERGES: usize = 10;

/// Форма `runs.git`; тексты коммитов и пути не попадают ни в журнал, ни в `Debug`.
#[derive(Clone, Default, Serialize, Deserialize)]
struct StoredGit {
    #[serde(default)]
    available: bool,
    #[serde(default)]
    head_before: String,
    #[serde(default)]
    head_after: String,
    #[serde(default)]
    dirty: bool,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    commits: Vec<StoredCommit>,
    #[serde(default)]
    files: Vec<StoredFile>,
    /// Проба слияния веток делегатов в HEAD на конец хода; пусто у старого воркера.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    merges: Vec<StoredMerge>,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredMerge {
    branch: String,
    #[serde(default)]
    tip: String,
    #[serde(default)]
    unmerged: u32,
    #[serde(default)]
    missing: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredCommit {
    sha: String,
    subject: String,
    /// Время коммита в миллисекундах Unix; 0, если старый воркер его не прислал.
    #[serde(default, skip_serializing_if = "is_zero")]
    committed_at_ms: i64,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredFile {
    path: String,
    status: String,
}

impl From<&GitFacts> for StoredGit {
    fn from(facts: &GitFacts) -> Self {
        Self {
            available: facts.available,
            head_before: facts.head_before.clone(),
            head_after: facts.head_after.clone(),
            dirty: facts.dirty,
            truncated: facts.truncated,
            commits: facts
                .commits
                .iter()
                .map(|c| StoredCommit {
                    sha: c.sha.clone(),
                    subject: c.subject.clone(),
                    committed_at_ms: c.committed_at_ms,
                })
                .collect(),
            files: facts
                .files
                .iter()
                .map(|f| StoredFile {
                    path: f.path.clone(),
                    status: f.status.clone(),
                })
                .collect(),
            merges: facts
                .merges
                .iter()
                .map(|m| StoredMerge {
                    branch: m.branch.clone(),
                    tip: m.tip.clone(),
                    unmerged: m.unmerged,
                    missing: m.missing,
                })
                .collect(),
        }
    }
}

impl StoredGit {
    /// Позднее состояние дописывает коммиты, заменяет конец и подменяет статус файла.
    fn merge(mut self, later: Self) -> Self {
        if !self.available {
            return later;
        }
        if !later.available {
            return self;
        }
        self.head_after = later.head_after;
        self.dirty = later.dirty;
        // Слияние — снимок на конец хода: позднее состояние заменяет прежнее целиком.
        if !later.merges.is_empty() {
            self.merges = later.merges;
        }
        self.truncated |= later.truncated;
        for commit in later.commits {
            if !self.commits.iter().any(|c| c.sha == commit.sha) {
                self.commits.push(commit);
            }
        }
        for file in later.files {
            match self.files.iter_mut().find(|f| f.path == file.path) {
                Some(known) => known.status = file.status,
                None => self.files.push(file),
            }
        }
        if self.commits.len() > MAX_GIT_COMMITS {
            self.commits.truncate(MAX_GIT_COMMITS);
            self.truncated = true;
        }
        if self.files.len() > MAX_GIT_FILES {
            self.files.truncate(MAX_GIT_FILES);
            self.truncated = true;
        }
        self
    }
}

fn clip_text(text: &mut String, max: usize) -> bool {
    text.retain(|c| c != '\0');
    if text.len() <= max {
        return false;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

/// Хаб не доверяет воркеру: пределы и NUL (jsonb его не хранит) проверяются заново.
pub fn bound_git(facts: &mut GitFacts) {
    let mut truncated = facts.truncated;
    clip_text(&mut facts.head_before, 64);
    clip_text(&mut facts.head_after, 64);
    if facts.commits.len() > MAX_GIT_COMMITS {
        facts.commits.truncate(MAX_GIT_COMMITS);
        truncated = true;
    }
    if facts.files.len() > MAX_GIT_FILES {
        facts.files.truncate(MAX_GIT_FILES);
        truncated = true;
    }
    for commit in &mut facts.commits {
        clip_text(&mut commit.sha, 64);
        truncated |= clip_text(&mut commit.subject, MAX_GIT_SUBJECT_BYTES);
    }
    for file in &mut facts.files {
        clip_text(&mut file.status, 8);
        truncated |= clip_text(&mut file.path, MAX_GIT_PATH_BYTES);
    }
    facts.merges.truncate(MAX_GIT_MERGES);
    // Обрезанное имя ветки или вершина ни с чем не совпадут: такую запись проще выбросить.
    facts
        .merges
        .retain(|m| !m.branch.contains('\0') && m.branch.len() <= 255 && m.tip.len() <= 64);
    facts.truncated = truncated;
    while facts.encoded_len() > MAX_GIT_BYTES {
        facts.truncated = true;
        if facts.files.pop().is_none() && facts.commits.pop().is_none() {
            break;
        }
    }
}

const EXACT_WINDOW: chrono::Duration = chrono::Duration::seconds(60);

async fn provider_of_input(
    conn: &mut PgConnection,
    input_command_id: Uuid,
    run: &ExecutionRef,
) -> Result<Option<(Option<&'static str>, String)>, sqlx::Error> {
    let harness: Option<String> = sqlx::query_scalar("select c.harness from conversations c join commands cmd on cmd.conversation_id=c.id where cmd.id=$1 and cmd.kind='deliver_input' and cmd.execution_id=$2 and c.id=$3 and c.machine_id=$4")
        .bind(input_command_id).bind(run.execution_id).bind(run.conversation_id).bind(run.machine_id).fetch_optional(&mut *conn).await?;
    let Some(harness) = harness else {
        return Ok(None);
    };
    // Учётная запись хода — метка харнесса на машине разговора: недельные снимки и
    // пересечения считаются внутри неё.
    let account = crate::limits::harness_account(conn, run.machine_id, &harness).await?;
    Ok(Some((
        canterlot_proto::harness::provider_of(&harness),
        account,
    )))
}

pub async fn start_in_tx(
    conn: &mut PgConnection,
    input_command_id: Uuid,
    run: &ExecutionRef,
    at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let Some((provider, account)) = provider_of_input(conn, input_command_id, run).await? else {
        return Ok(());
    };
    let inserted = sqlx::query("insert into runs(input_command_id,execution_id,conversation_id,provider,started_at,weekly_before_permille,exact,account) values($1,$2,$3,$4,$5,(select weekly_used_permille from provider_limits where provider=$4 and account=$7),$6,$7) on conflict do nothing")
        .bind(input_command_id).bind(run.execution_id).bind(run.conversation_id).bind(provider).bind(at).bind(now - at <= EXACT_WINDOW).bind(&account).execute(&mut *conn).await?.rows_affected();
    if inserted > 0
        && let Some(provider) = provider
    {
        refresh_overlap(conn, provider, &account, at).await?;
    }
    Ok(())
}

/// Исход хода для столбца `runs.outcome`; `None` у старого воркера без поля.
fn outcome_of(end: i32) -> Option<&'static str> {
    use canterlot_proto::worker::v1::RunEnd;
    match RunEnd::try_from(end).ok()? {
        RunEnd::Completed => Some("completed"),
        RunEnd::Failed => Some("failed"),
        RunEnd::Interrupted => Some("interrupted"),
        RunEnd::Unspecified => None,
    }
}

pub async fn finish_in_tx(
    conn: &mut PgConnection,
    fact: &RunFinished,
    run: &ExecutionRef,
    at: DateTime<Utc>,
    now: DateTime<Utc>,
    prices: &crate::pricing::PriceBook,
) -> Result<bool, sqlx::Error> {
    let command = Uuid::parse_str(&fact.input_command_id)
        .map_err(|_| sqlx::Error::InvalidArgument("invalid run command".into()))?;
    let Some((provider, account)) = provider_of_input(conn, command, run).await? else {
        return Ok(false);
    };
    let duration = number(fact.duration_ms)?;
    let restored = chrono::Duration::try_milliseconds(duration)
        .and_then(|d| at.checked_sub_signed(d))
        .ok_or_else(|| sqlx::Error::InvalidArgument("invalid run duration".into()))?;
    // Ход без сохранённого начала восстанавливается по длительности и исключается из оценки.
    sqlx::query("insert into runs(input_command_id,execution_id,conversation_id,provider,started_at,exact,account) values($1,$2,$3,$4,$5,false,$6) on conflict do nothing")
        .bind(command).bind(run.execution_id).bind(run.conversation_id).bind(provider).bind(restored).bind(&account).execute(&mut *conn).await?;
    let started: DateTime<Utc> =
        sqlx::query_scalar("select started_at from runs where input_command_id=$1")
            .bind(command)
            .fetch_one(&mut *conn)
            .await?;
    if let Some(provider) = provider {
        lock_provider_runs(conn, provider, &account, started).await?;
    }
    // Подпись отказа — из категории и текста блока ошибки этого хода. Блок закрыт
    // раньше конца хода, поэтому читается здесь; без блока остаётся категория.
    let error_signature = if outcome_of(fact.end) == Some("failed") {
        let text = crate::blocks::last_error_text(conn, run.conversation_id, command).await?;
        // Ни категории, ни текста — сравнивать нечего: старый воркер без обоих полей.
        (!fact.error_category.is_empty() || !text.trim().is_empty())
            .then(|| crate::delivery::repeated_failure::signature(&fact.error_category, &text))
    } else {
        None
    };
    let changed=sqlx::query("update runs set finished_at=started_at+($2::bigint * interval '1 millisecond'),duration_ms=$2,outcome=$7,error_category=nullif($8,''),error_signature=$9,last_block_seq=(select max(created_seq) from blocks where conversation_id=(select conversation_id from runs where input_command_id=$1)),context_tokens=$3,context_window_tokens=$4,weekly_after_permille=(select weekly_used_permille from provider_limits where provider=runs.provider and account=runs.account),exact=exact and $5,git=coalesce($6,git),forced_close=false,working_ms=null,finish_count=finish_count+1 where input_command_id=$1 and (finished_at is null or forced_close)")
        .bind(command).bind(duration).bind(context_value(fact.context_tokens)?).bind(context_value(fact.context_window_tokens)?).bind(now - at <= EXACT_WINDOW).bind(git_json(fact)?).bind(outcome_of(fact.end)).bind(&fact.error_category).bind(error_signature).execute(&mut *conn).await?.rows_affected();
    if changed == 0 {
        if fact.adopted {
            // Номер конца хода: задание продолжения, поставленное после прежнего конца,
            // видит, что ход кончился ещё раз.
            sqlx::query("update runs set finish_count=finish_count+1 where input_command_id=$1")
                .bind(command)
                .execute(&mut *conn)
                .await?;
            add_adopted(conn, command, fact, prices).await?;
            announce_cost(conn, command, run).await?;
            // Приписанный запуск — отдельная запись журнала и отдельный конец хода:
            // обычный повтор итога отсекается ещё курсором приёма, а этот сегмент
            // должен решать о продолжении сам.
            return Ok(true);
        }
        return Ok(false);
    }
    // Блок, ещё не закрытый к настоящему концу хода, уже не ответ этого хода: позднее
    // закрытие живой подсказки не оживляет. Закрытые блоки не трогаем — повторный
    // финал по ним остаётся прежним, а границу даёт факт конца в этой же транзакции.
    sqlx::query("update blocks set inline_suggestion_revision=null where conversation_id=$1 and execution_id=$2 and input_command_id=$3 and state<>'final' and inline_suggestion_revision is not null")
        .bind(run.conversation_id)
        .bind(run.execution_id)
        .bind(command)
        .execute(&mut *conn)
        .await?;
    store_working(conn, command).await?;
    crate::test_summary::store_in_tx(conn, command).await?;
    for usage in &fact.usage {
        let (cost, source, complete) = usage_cost(usage, prices);
        sqlx::query("insert into run_model_usage(input_command_id,model,agent,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,cost_micro_usd,cost_source,cost_complete) values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) on conflict(input_command_id,model,agent) do update set input_tokens=excluded.input_tokens,output_tokens=excluded.output_tokens,cache_read_tokens=excluded.cache_read_tokens,cache_write_tokens=excluded.cache_write_tokens,cost_micro_usd=excluded.cost_micro_usd,cost_source=excluded.cost_source,cost_complete=excluded.cost_complete")
            .bind(command).bind(&usage.model).bind(if usage.agent.is_empty(){"main"}else{&usage.agent}).bind(number(usage.input_tokens)?).bind(number(usage.output_tokens)?).bind(number(usage.cache_read_tokens)?).bind(number(usage.cache_write_tokens)?).bind(cost).bind(source).bind(complete).execute(&mut *conn).await?;
    }
    if let Some(provider) = provider {
        refresh_overlap(conn, provider, &account, started).await?;
    }
    announce_cost(conn, command, run).await?;
    Ok(true)
}

/// Расход хода изменился: клиент обновляет строку цены под ответом без запроса.
async fn announce_cost(
    conn: &mut PgConnection,
    command: Uuid,
    run: &ExecutionRef,
) -> Result<(), sqlx::Error> {
    let Some(view) = crate::history::run_costs(conn, run.conversation_id, &[command])
        .await?
        .pop()
    else {
        return Ok(());
    };
    let payload = serde_json::to_value(&view).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    crate::events::append(
        conn,
        crate::events::NewEvent {
            scope: crate::events::Scope::Conversation {
                id: run.conversation_id,
            },
            kind: "run_cost_updated",
            conversation_id: Some(run.conversation_id),
            execution_id: Some(run.execution_id),
            payload,
            correlation_id: Uuid::now_v7(),
        },
    )
    .await?;
    Ok(())
}

/// Исполнение закончилось, а конца хода не было (CLI умер посреди хода): открытые ходы
/// закрываются временем конечного перехода и исключаются из точной оценки лимита.
pub async fn close_open_in_tx(
    conn: &mut PgConnection,
    execution_id: Uuid,
) -> Result<(), sqlx::Error> {
    let open: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
        "select provider, account, min(started_at) from runs
         where execution_id=$1 and finished_at is null and provider is not null
         group by provider, account",
    )
    .bind(execution_id)
    .fetch_all(&mut *conn)
    .await?;
    for (provider, account, since) in &open {
        lock_provider_runs(conn, provider, account, *since).await?;
    }
    let closed: Vec<Uuid> = sqlx::query_scalar("update runs set finished_at=greatest(started_at,now()),duration_ms=(extract(epoch from (greatest(started_at,now())-started_at))*1000)::bigint,exact=false,forced_close=true where execution_id=$1 and finished_at is null returning input_command_id")
        .bind(execution_id)
        .fetch_all(&mut *conn)
        .await?;
    for command in closed {
        store_working(conn, command).await?;
        crate::test_summary::store_in_tx(conn, command).await?;
    }
    for (provider, account, since) in &open {
        refresh_overlap(conn, provider, account, *since).await?;
    }
    Ok(())
}

/// Факты git хода, который CLI не закончил: воркер снял их после смерти CLI и прислал с
/// конечным состоянием. Они ложатся на последний ход, закрытый хабом без фактов; ход
/// остаётся прерванным (`forced_close`), а обычный конец хода они не трогают.
pub async fn store_interrupted_git(
    conn: &mut PgConnection,
    execution_id: Uuid,
    git: &GitFacts,
) -> Result<(), sqlx::Error> {
    if !git.available {
        return Ok(());
    }
    let value =
        serde_json::to_value(StoredGit::from(git)).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    sqlx::query(
        "update runs set git=$2 where input_command_id=(
           select input_command_id from runs
            where execution_id=$1 and forced_close and git is null
            order by started_at desc, input_command_id desc limit 1)",
    )
    .bind(execution_id)
    .bind(value)
    .execute(conn)
    .await?;
    Ok(())
}

/// Рабочее время закрытого хода: представление считает его, пока `working_ms` пуст.
async fn store_working(conn: &mut PgConnection, command: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("update runs r set working_ms=w.working_ms from run_working w where w.input_command_id=r.input_command_id and r.input_command_id=$1")
        .bind(command)
        .execute(conn)
        .await?;
    Ok(())
}

// Ход уже закончен, а запуск без ввода тратит лимит дальше: его расход идёт к той же команде,
// контекст обновляется, длительность хода остаётся.
async fn add_adopted(
    conn: &mut PgConnection,
    command: Uuid,
    fact: &RunFinished,
    prices: &crate::pricing::PriceBook,
) -> Result<(), sqlx::Error> {
    if fact.context_tokens > 0 {
        sqlx::query(
            "update runs set context_tokens=$2,context_window_tokens=$3 where input_command_id=$1",
        )
        .bind(command)
        .bind(context_value(fact.context_tokens)?)
        .bind(context_value(fact.context_window_tokens)?)
        .execute(&mut *conn)
        .await?;
    }
    merge_git(conn, command, fact).await?;
    crate::test_summary::store_in_tx(conn, command).await?;
    for usage in &fact.usage {
        let (cost, source, complete) = usage_cost(usage, prices);
        // Известные суммы складываются; часть без цены не стирает известную, а делает ход неполным.
        sqlx::query("insert into run_model_usage(input_command_id,model,agent,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,cost_micro_usd,cost_source,cost_complete) values($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) on conflict(input_command_id,model,agent) do update set input_tokens=run_model_usage.input_tokens+excluded.input_tokens,output_tokens=run_model_usage.output_tokens+excluded.output_tokens,cache_read_tokens=run_model_usage.cache_read_tokens+excluded.cache_read_tokens,cache_write_tokens=run_model_usage.cache_write_tokens+excluded.cache_write_tokens,cost_micro_usd=case when run_model_usage.cost_micro_usd is null and excluded.cost_micro_usd is null then null else coalesce(run_model_usage.cost_micro_usd,0)+coalesce(excluded.cost_micro_usd,0) end,cost_source=coalesce(run_model_usage.cost_source,excluded.cost_source),cost_complete=case when run_model_usage.cost_micro_usd is null and excluded.cost_micro_usd is null then true else run_model_usage.cost_complete and excluded.cost_complete and run_model_usage.cost_micro_usd is not null and excluded.cost_micro_usd is not null end")
            .bind(command).bind(&usage.model).bind(if usage.agent.is_empty(){"main"}else{&usage.agent}).bind(number(usage.input_tokens)?).bind(number(usage.output_tokens)?).bind(number(usage.cache_read_tokens)?).bind(number(usage.cache_write_tokens)?).bind(cost).bind(source).bind(complete).execute(&mut *conn).await?;
    }
    Ok(())
}

/// Цена, её источник и полнота: названная CLI, иначе по таблице хаба, иначе неизвестна.
/// Сумма от CLI, названная лишь за часть шагов (`CliPartial`), — известная нижняя граница:
/// неполная, пока хаб не умеет оценить остаток. Неизвестная цена полнотой не помечается.
/// Свои токены Codex отдаёт уже без повторов: кеш вычтен из входа, рассуждения лежат в выходе.
fn usage_cost(
    usage: &canterlot_proto::worker::v1::ModelUsage,
    prices: &crate::pricing::PriceBook,
) -> (Option<i64>, Option<&'static str>, bool) {
    let known = |micro: u64| i64::try_from(micro).unwrap_or(i64::MAX);
    if let Some(micro) = usage.cost_micro_usd {
        let partial =
            usage.cost_source == canterlot_proto::worker::v1::CostSource::CliPartial as i32;
        return (Some(known(micro)), Some("cli"), !partial);
    }
    let tokens = crate::pricing::Tokens {
        input: usage.input_tokens,
        output: usage.output_tokens,
        cache_read: usage.cache_read_tokens,
        cache_write: usage.cache_write_tokens,
    };
    match prices.cost_micro_usd(&usage.model, tokens) {
        Some(micro) => (Some(known(micro)), Some("prices"), true),
        None => (None, None, true),
    }
}

fn git_json(fact: &RunFinished) -> Result<Option<serde_json::Value>, sqlx::Error> {
    fact.git
        .as_ref()
        .map(|git| serde_json::to_value(StoredGit::from(git)))
        .transpose()
        .map_err(|e| sqlx::Error::Encode(Box::new(e)))
}

// Приписанный запуск дописывает свои факты к уже сохранённым фактам хода.
async fn merge_git(
    conn: &mut PgConnection,
    command: Uuid,
    fact: &RunFinished,
) -> Result<(), sqlx::Error> {
    let Some(later) = fact.git.as_ref().map(StoredGit::from) else {
        return Ok(());
    };
    let stored: Option<serde_json::Value> =
        sqlx::query_scalar("select git from runs where input_command_id=$1 for update")
            .bind(command)
            .fetch_one(&mut *conn)
            .await?;
    let merged = match stored.and_then(|v| serde_json::from_value::<StoredGit>(v).ok()) {
        Some(known) => known.merge(later),
        None => later,
    };
    let value = serde_json::to_value(merged).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    sqlx::query("update runs set git=$2 where input_command_id=$1")
        .bind(command)
        .bind(value)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

// Строки провайдера, чей интервал кончается позже `since`, блокируются в одном порядке.
async fn lock_provider_runs(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
    since: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query("select input_command_id from runs where provider=$1 and account=$3 and coalesce(finished_at,'infinity')>$2 order by input_command_id for update")
        .bind(provider).bind(since).bind(account).fetch_all(conn).await?;
    Ok(())
}

// Незавершённый ход считается открытым; затрагиваются только строки, кончающиеся позже `since`.
// Ходы пересекаются только внутри одной учётной записи: прирост недели у каждой свой.
async fn refresh_overlap(
    conn: &mut PgConnection,
    provider: &str,
    account: &str,
    since: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    lock_provider_runs(conn, provider, account, since).await?;
    sqlx::query("with calc as (select a.input_command_id id, exists(select 1 from runs b where b.provider=a.provider and b.account=a.account and b.input_command_id<>a.input_command_id and a.started_at<coalesce(b.finished_at,'infinity') and b.started_at<coalesce(a.finished_at,'infinity')) o from runs a where a.provider=$1 and a.account=$3 and coalesce(a.finished_at,'infinity')>$2) update runs r set overlapped=calc.o from calc where r.input_command_id=calc.id and r.overlapped is distinct from calc.o")
        .bind(provider).bind(since).bind(account).execute(conn).await?;
    Ok(())
}

fn number(value: u64) -> Result<i64, sqlx::Error> {
    i64::try_from(value).map_err(|_| sqlx::Error::InvalidArgument("run counter overflow".into()))
}

// Протокол кодирует отсутствие счётчика нулём: в хранение идёт пустота, а не ноль.
fn context_value(value: u64) -> Result<Option<i64>, sqlx::Error> {
    if value == 0 {
        return Ok(None);
    }
    number(value).map(Some)
}
