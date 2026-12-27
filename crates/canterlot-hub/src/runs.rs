use std::collections::{BTreeSet, HashMap, HashSet};

use crate::{blocks::ExecutionRef, delivery::repeated_failure::Failure};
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
    #[allow(clippy::type_complexity)]
    let row: Option<(String, String, Option<String>, Option<Vec<u8>>)> = sqlx::query_as(
        "select c.harness, cmd.kind, b.account, r.binding
           from conversations c
           join commands cmd on cmd.conversation_id=c.id
           left join go_command_bindings b on b.command_id=cmd.id
           left join go_native_reservations r on r.command_id=cmd.id
          where cmd.id=$1 and cmd.kind in ('deliver_input','go_input','go_native_input')
            and cmd.execution_id=$2 and c.id=$3 and c.machine_id=$4",
    )
    .bind(input_command_id)
    .bind(run.execution_id)
    .bind(run.conversation_id)
    .bind(run.machine_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((harness, kind, named_account, native_binding)) = row else {
        return Ok(None);
    };
    if kind == "go_native_input" {
        use prost::Message;
        let Some(binding) = native_binding.and_then(|bytes| {
            canterlot_proto::worker::v1::GoNativeExecutionBinding::decode(bytes.as_slice()).ok()
        }) else {
            return Ok(None);
        };
        if !canterlot_proto::go_native_execution::valid_binding(&binding)
            || binding.target_machine_id != run.machine_id.to_string()
        {
            return Ok(None);
        }
        return Ok(Some((
            Some(crate::quota_lifecycle::GO_SUBSCRIPTION),
            binding.usage_source,
        )));
    }
    if kind == "go_input" {
        let Some(account) = named_account else {
            return Ok(None);
        };
        return Ok(Some((
            Some(crate::quota_lifecycle::GO_SUBSCRIPTION),
            account,
        )));
    }
    // Учётная запись хода — метка харнесса на машине разговора: недельные снимки и
    // пересечения считаются внутри неё.
    let account = crate::limits::harness_account(conn, run.machine_id, &harness).await?;
    Ok(Some((
        canterlot_proto::harness::provider_of(&harness),
        account,
    )))
}

async fn weekly_sample_for_run_in_tx(
    conn: &mut PgConnection,
    command: Uuid,
    provider: Option<&'static str>,
    account: &str,
) -> Result<Option<i32>, sqlx::Error> {
    let Some(provider) = provider else {
        return Ok(None);
    };
    let eligible =
        match crate::quota_store::dispatch_assignment_for_command_in_tx(&mut *conn, command).await?
        {
            crate::quota_store::CommandAssignment::Missing => true,
            crate::quota_store::CommandAssignment::Ambiguous => false,
            crate::quota_store::CommandAssignment::Unique(assignment) => match &assignment.target {
                crate::quota_identity::BindingTarget::Pair(pair) => {
                    pair.subscription.as_str() == provider && pair.account.as_str() == account
                }
                crate::quota_identity::BindingTarget::Outside => false,
            },
        };
    if !eligible {
        return Ok(None);
    }
    let sample: Option<Option<i32>> = sqlx::query_scalar(
        "select weekly_used_permille from provider_limits where provider=$1 and account=$2",
    )
    .bind(provider)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(sample.flatten())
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
    let weekly_before =
        weekly_sample_for_run_in_tx(conn, input_command_id, provider, &account).await?;
    let inserted = sqlx::query("insert into runs(input_command_id,execution_id,conversation_id,provider,started_at,weekly_before_permille,exact,account) values($1,$2,$3,$4,$5,$6,$7,$8) on conflict do nothing")
        .bind(input_command_id).bind(run.execution_id).bind(run.conversation_id).bind(provider).bind(at).bind(weekly_before).bind(now - at <= EXACT_WINDOW).bind(&account).execute(&mut *conn).await?.rows_affected();
    if inserted > 0 && provider.is_some() {
        refresh_overlap(conn, &[input_command_id], at).await?;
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
    Ok(finish_classified_in_tx(conn, fact, run, at, now, prices)
        .await?
        .is_some())
}

pub(crate) async fn finish_classified_in_tx(
    conn: &mut PgConnection,
    fact: &RunFinished,
    run: &ExecutionRef,
    at: DateTime<Utc>,
    now: DateTime<Utc>,
    prices: &crate::pricing::PriceBook,
) -> Result<Option<Failure>, sqlx::Error> {
    let command = Uuid::parse_str(&fact.input_command_id)
        .map_err(|_| sqlx::Error::InvalidArgument("invalid run command".into()))?;
    let Some((provider, account)) = provider_of_input(conn, command, run).await? else {
        return Ok(None);
    };
    let duration = number(fact.duration_ms)?;
    let restored = chrono::Duration::try_milliseconds(duration)
        .and_then(|d| at.checked_sub_signed(d))
        .ok_or_else(|| sqlx::Error::InvalidArgument("invalid run duration".into()))?;
    // Ход без сохранённого начала восстанавливается по длительности и исключается из оценки.
    sqlx::query("insert into runs(input_command_id,execution_id,conversation_id,provider,started_at,exact,account) values($1,$2,$3,$4,$5,false,$6) on conflict do nothing")
        .bind(command).bind(run.execution_id).bind(run.conversation_id).bind(provider).bind(restored).bind(&account).execute(&mut *conn).await?;
    let (started, stored_provider, stored_account): (DateTime<Utc>, Option<String>, String) =
        sqlx::query_as("select started_at, provider, account from runs where input_command_id=$1")
            .bind(command)
            .fetch_one(&mut *conn)
            .await?;
    let same_physical = matches!(
        (stored_provider.as_deref(), provider),
        (Some(stored), Some(current)) if stored == current
    ) && stored_account == account;
    let weekly_after = if same_physical {
        weekly_sample_for_run_in_tx(conn, command, provider, &account).await?
    } else {
        None
    };
    if provider.is_some() {
        prelock_overlap(conn, &[command], started).await?;
    }
    let codex = provider == Some("codex");
    let failure = if outcome_of(fact.end) == Some("failed") {
        let (text, summary) = if codex {
            crate::blocks::codex_error(conn, run, command).await?
        } else {
            (
                crate::blocks::last_error_text(conn, run.conversation_id, command).await?,
                String::new(),
            )
        };
        Failure::classify(codex, &fact.error_category, &text, &summary)
    } else {
        Failure::default()
    };
    let changed=sqlx::query("update runs set finished_at=started_at+($2::bigint * interval '1 millisecond'),duration_ms=$2,outcome=$7,error_category=nullif($8,''),error_signature=$9,last_block_seq=(select max(created_seq) from blocks where conversation_id=(select conversation_id from runs where input_command_id=$1)),context_tokens=$3,context_window_tokens=$4,weekly_after_permille=$10,exact=exact and $5,git=coalesce($6,git),forced_close=false,working_ms=null,finish_count=finish_count+1 where input_command_id=$1 and (finished_at is null or forced_close)")
        .bind(command).bind(duration).bind(context_value(fact.context_tokens)?).bind(context_value(fact.context_window_tokens)?).bind(now - at <= EXACT_WINDOW).bind(git_json(fact)?).bind(outcome_of(fact.end)).bind(&failure.category).bind(&failure.signature).bind(weekly_after).execute(&mut *conn).await?.rows_affected();
    if changed == 0 {
        if fact.adopted {
            // Номер конца хода: задание продолжения, поставленное после прежнего конца,
            // видит, что ход кончился ещё раз.
            // Для Codex категория и подпись относятся к последнему сегменту.
            // Исход, длительность и граница первоначального ответа не меняются.
            let finish: i32 = sqlx::query_scalar(
                "update runs set finish_count=finish_count+1,
                   error_category=case when $3 then nullif($4,'') else error_category end,
                   error_signature=case when $3 then $5 else error_signature end
                 where input_command_id=$1 and execution_id=$2 returning finish_count",
            )
            .bind(command)
            .bind(run.execution_id)
            .bind(codex)
            .bind(&failure.category)
            .bind(&failure.signature)
            .fetch_one(&mut *conn)
            .await?;
            add_adopted(conn, command, fact, prices).await?;
            announce_cost(conn, command, run).await?;
            if codex {
                crate::blocks::close_codex_segment(conn, run, command, finish).await?;
            }
            // Приписанный запуск — отдельная запись журнала и отдельный конец хода:
            // обычный повтор итога отсекается ещё курсором приёма, а этот сегмент
            // должен решать о продолжении сам.
            return Ok(Some(failure));
        }
        return Ok(None);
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
    if provider.is_some() {
        refresh_overlap(conn, &[command], started).await?;
    }
    announce_cost(conn, command, run).await?;
    Ok(Some(failure))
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
    let open: Vec<(Uuid, DateTime<Utc>)> = sqlx::query_as(
        "select input_command_id, started_at from runs
          where execution_id=$1 and finished_at is null and provider is not null
          order by input_command_id",
    )
    .bind(execution_id)
    .fetch_all(&mut *conn)
    .await?;
    let ids: Vec<Uuid> = open.iter().map(|row| row.0).collect();
    let since = open.iter().map(|row| row.1).min();
    if let Some(since) = since {
        prelock_overlap(conn, &ids, since).await?;
    }
    let closed: Vec<Uuid> = sqlx::query_scalar("update runs set finished_at=greatest(started_at,now()),duration_ms=(extract(epoch from (greatest(started_at,now())-started_at))*1000)::bigint,exact=false,forced_close=true where execution_id=$1 and finished_at is null returning input_command_id")
        .bind(execution_id)
        .fetch_all(&mut *conn)
        .await?;
    for command in closed {
        store_working(conn, command).await?;
        crate::test_summary::store_in_tx(conn, command).await?;
    }
    if let Some(since) = since {
        refresh_overlap(conn, &ids, since).await?;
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

struct OverlapRun {
    input_command_id: Uuid,
    provider: String,
    account: String,
    started_at: DateTime<Utc>,
    ended: DateTime<Utc>,
    pair_keys: HashSet<(String, String)>,
    has_physical: bool,
    // Печать одна, но у команды была ещё попытка без печати: канал не доказан.
    uncertain_pair: bool,
}

fn overlaps(a: &OverlapRun, b: &OverlapRun) -> bool {
    if a.started_at >= b.ended || b.started_at >= a.ended {
        return false;
    }
    if !a.pair_keys.is_disjoint(&b.pair_keys) {
        return true;
    }
    // Вне подписки и старые строки без назначения считаются по физическому источнику;
    // пара подписки с независимым API по одной машине не пересекается.
    if a.has_physical && b.has_physical && a.provider == b.provider && a.account == b.account {
        return true;
    }
    // Неопределённая атрибуция смешанных попыток может относится к любой паре
    // той же учётной записи: не подтверждать точность чужого прироста.
    if a.uncertain_pair && b.pair_keys.iter().any(|(_, account)| account == &a.account) {
        return true;
    }
    if b.uncertain_pair && a.pair_keys.iter().any(|(_, account)| account == &b.account) {
        return true;
    }
    a.uncertain_pair
        && b.uncertain_pair
        && a.account == b.account
        && (a.pair_keys.is_empty() || b.pair_keys.is_empty())
}

type OverlapRow = (
    Uuid,
    Option<String>,
    String,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
    String,
    String,
);

type AssignmentTarget = (String, Option<String>, Option<String>);
type AttemptAssignment = (i32, AssignmentTarget);
type AssignmentRow = (Uuid, i32, String, Option<String>, Option<String>);
type CommandAttemptRow = (Uuid, i32, i32);
type EarlyAnchor = (DateTime<Utc>, Option<DateTime<Utc>>);

async fn build_overlap_runs(
    conn: &mut PgConnection,
    rows: Vec<OverlapRow>,
) -> Result<Vec<OverlapRun>, sqlx::Error> {
    let ids: Vec<Uuid> = rows.iter().map(|row| row.0).collect();
    let commands: HashMap<Uuid, (i32, i32)> = sqlx::query_as::<_, CommandAttemptRow>(
        "select id, dispatch_attempt, proven_unsent_through
           from commands where id = any($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(|(id, attempt, proof)| (id, (attempt, proof)))
    .collect();
    let mut assignments: HashMap<Uuid, Vec<AttemptAssignment>> = HashMap::new();
    for (command, attempt, target_kind, subscription, account) in
        sqlx::query_as::<_, AssignmentRow>(
            "select command_id, dispatch_attempt, target_kind, subscription, account
           from quota_dispatch_assignments where command_id = any($1)",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?
    {
        assignments
            .entry(command)
            .or_default()
            .push((attempt, (target_kind, subscription, account)));
    }
    Ok(rows
        .into_iter()
        .map(
            |(input_command_id, provider, account, started_at, finished_at, model, harness)| {
                let (attempt, proof) = commands.get(&input_command_id).copied().unwrap_or((1, 0));
                let entries: Vec<AssignmentTarget> = assignments
                    .remove(&input_command_id)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|(assignment_attempt, _)| *assignment_attempt > proof)
                    .map(|(_, target)| target)
                    .collect();
                let count = entries.len();
                let mut pair_keys = HashSet::new();
                let mut has_outside = false;
                for (target_kind, subscription, target_account) in entries {
                    if target_kind == "pair" {
                        if let (Some(subscription), Some(target_account)) =
                            (subscription, target_account)
                        {
                            pair_keys.insert((subscription, target_account));
                        }
                    } else if target_kind == "outside" {
                        has_outside = true;
                    }
                }
                let provider = provider.unwrap_or_default();
                // Старый однопровайдерный ход без модели и печати всё ещё тратит
                // единственную подписку харнесса: выводим ту же пару, чтобы не
                // подтверждать точность общего прироста.
                if count == 0
                    && model.is_empty()
                    && let Some(pair) =
                        crate::quota_identity::legacy_native_pair(&harness, &provider, &account)
                {
                    pair_keys.insert((pair.subscription, pair.account));
                }
                let unproven = attempt.saturating_sub(proof);
                // Нет печати (старая строка) с известной моделью или попытка без
                // печати рядом с печатью: канал не доказан.
                let uncertain_pair = (count > 0
                    && unproven > i32::try_from(count).unwrap_or(i32::MAX))
                    || (count == 0 && !model.is_empty());
                OverlapRun {
                    input_command_id,
                    provider,
                    account,
                    started_at,
                    ended: finished_at.unwrap_or(DateTime::<Utc>::MAX_UTC),
                    pair_keys,
                    has_physical: count == 0 || has_outside || uncertain_pair,
                    uncertain_pair,
                }
            },
        )
        .collect())
}

#[derive(Default)]
struct OverlapKeys {
    pair_subs: Vec<String>,
    pair_accounts: Vec<String>,
    physical_providers: Vec<String>,
    physical_accounts: Vec<String>,
    uncertain_accounts: Vec<String>,
    pair_target_accounts: Vec<String>,
}

fn overlap_keys(runs: &[OverlapRun]) -> OverlapKeys {
    let mut pairs = BTreeSet::new();
    let mut physical = BTreeSet::new();
    let mut uncertain = BTreeSet::new();
    let mut target_accounts = BTreeSet::new();
    for run in runs {
        for pair in &run.pair_keys {
            pairs.insert(pair.clone());
            target_accounts.insert(pair.1.clone());
        }
        if run.has_physical {
            physical.insert((run.provider.clone(), run.account.clone()));
        }
        if run.uncertain_pair {
            uncertain.insert(run.account.clone());
        }
    }
    let (pair_subs, pair_accounts) = pairs.into_iter().unzip();
    let (physical_providers, physical_accounts) = physical.into_iter().unzip();
    OverlapKeys {
        pair_subs,
        pair_accounts,
        physical_providers,
        physical_accounts,
        uncertain_accounts: uncertain.into_iter().collect(),
        pair_target_accounts: target_accounts.into_iter().collect(),
    }
}

async fn overlap_rows_by_ids(
    conn: &mut PgConnection,
    ids: &[Uuid],
) -> Result<Vec<OverlapRow>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids = ids.to_vec();
    sqlx::query_as::<_, OverlapRow>(
        "select r.input_command_id, r.provider, r.account, r.started_at, r.finished_at,
                c.model, c.harness
           from runs r join conversations c on c.id=r.conversation_id
          where r.input_command_id = any($1)
          order by r.input_command_id",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await
}

async fn overlap_candidate_ids(
    conn: &mut PgConnection,
    keys: &OverlapKeys,
    include_changed: &[Uuid],
    ended_after: DateTime<Utc>,
    started_before: Option<DateTime<Utc>>,
    ended_before: Option<DateTime<Utc>>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let include_changed = include_changed.to_vec();
    let (native_harnesses, native_providers): (Vec<String>, Vec<String>) =
        canterlot_proto::harness::HARNESS_PROVIDERS
            .iter()
            .filter_map(|(harness, _)| {
                crate::quota_identity::native_subscription_provider(harness)
                    .map(|provider| ((*harness).to_owned(), provider.to_owned()))
            })
            .unzip();
    sqlx::query_scalar::<_, Uuid>(
        "with changed_pairs as (
           select * from unnest($1::text[], $2::text[]) as t(subscription, account)
         ),
         changed_physical as (
           select * from unnest($3::text[], $4::text[]) as t(provider, account)
         ),
         native_harnesses as (
           select * from unnest($11::text[], $12::text[]) as t(harness, provider)
         )
         select r.input_command_id
           from runs r
           join commands cmd on cmd.id = r.input_command_id
           join conversations conv on conv.id = r.conversation_id
           cross join lateral (
             select
               (select count(*) from quota_dispatch_assignments a
                 where a.command_id = r.input_command_id
                   and a.dispatch_attempt > cmd.proven_unsent_through)::int as active_count,
               exists(select 1 from quota_dispatch_assignments a
                 where a.command_id = r.input_command_id
                   and a.dispatch_attempt > cmd.proven_unsent_through
                   and a.target_kind = 'outside') as has_outside,
               exists(select 1 from quota_dispatch_assignments a
                 join changed_pairs cp
                   on cp.subscription=a.subscription and cp.account=a.account
                 where a.command_id = r.input_command_id
                   and a.dispatch_attempt > cmd.proven_unsent_through
                   and a.target_kind = 'pair') as pair_matches,
               exists(select 1 from quota_dispatch_assignments a
                 where a.command_id = r.input_command_id
                   and a.dispatch_attempt > cmd.proven_unsent_through
                   and a.target_kind = 'pair'
                   and a.account = any($5::text[])) as pair_account_in_uncertain
           ) active
           cross join lateral (
             select
               active.active_count,
               (active.active_count = 0 or active.has_outside
                 or (active.active_count > 0
                     and cmd.dispatch_attempt - cmd.proven_unsent_through > active.active_count))
                 as has_physical,
               ((active.active_count > 0
                   and cmd.dispatch_attempt - cmd.proven_unsent_through > active.active_count)
                 or (active.active_count = 0 and conv.model <> '')) as uncertain,
               (active.active_count = 0 and conv.model = ''
                 and exists (
                   select 1 from native_harnesses nh
                     join changed_pairs cp
                       on cp.subscription = nh.provider and cp.account = r.account
                    where nh.harness = conv.harness and nh.provider = r.provider
                 )) as legacy_native
           ) k
          where r.provider is not null
            and (
              r.input_command_id = any($7::uuid[])
              or (
                coalesce(r.finished_at,'infinity'::timestamptz) > $8
                and ($9::timestamptz is null or r.started_at < $9::timestamptz)
                and ($10::timestamptz is null
                     or coalesce(r.finished_at,'infinity'::timestamptz) <= $10::timestamptz)
                and (
                  active.pair_matches
                  or k.legacy_native
                  or (k.has_physical and exists (
                       select 1 from changed_physical ch
                        where ch.provider = r.provider and ch.account = r.account))
                  or active.pair_account_in_uncertain
                  or (k.uncertain and r.account = any($6::text[]))
                  or (k.uncertain and r.account = any($5::text[]))
                )
              )
            )
          order by r.input_command_id",
    )
    .bind(&keys.pair_subs)
    .bind(&keys.pair_accounts)
    .bind(&keys.physical_providers)
    .bind(&keys.physical_accounts)
    .bind(&keys.uncertain_accounts)
    .bind(&keys.pair_target_accounts)
    .bind(&include_changed)
    .bind(ended_after)
    .bind(started_before)
    .bind(ended_before)
    .bind(&native_harnesses)
    .bind(&native_providers)
    .fetch_all(&mut *conn)
    .await
}

async fn lock_overlap_ids(conn: &mut PgConnection, ids: &[Uuid]) -> Result<Vec<Uuid>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids = ids.to_vec();
    sqlx::query_scalar::<_, Uuid>(
        "select input_command_id from runs
          where input_command_id = any($1)
          order by input_command_id for update",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await
}

async fn overlap_anchor_ids(
    conn: &mut PgConnection,
    changed_ids: &[Uuid],
    since: DateTime<Utc>,
) -> Result<(OverlapKeys, Vec<Uuid>), sqlx::Error> {
    let changed_rows = overlap_rows_by_ids(conn, changed_ids).await?;
    let changed = build_overlap_runs(conn, changed_rows).await?;
    let keys = overlap_keys(&changed);
    let ids = overlap_candidate_ids(conn, &keys, changed_ids, since, None, None).await?;
    Ok((keys, ids))
}

async fn prelock_overlap(
    conn: &mut PgConnection,
    changed_ids: &[Uuid],
    since: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let (_, ids) = overlap_anchor_ids(conn, changed_ids, since).await?;
    lock_overlap_ids(conn, &ids).await?;
    Ok(())
}

// Незавершённый ход считается открытым; затрагиваются только ходы с пересекающимся
// временем и потенциально общей эффективной, физической или неопределённой парой.
async fn refresh_overlap(
    conn: &mut PgConnection,
    changed_ids: &[Uuid],
    since: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if changed_ids.is_empty() {
        return Ok(());
    }
    let (keys, candidate_ids) = overlap_anchor_ids(conn, changed_ids, since).await?;
    let anchor_ids = lock_overlap_ids(conn, &candidate_ids).await?;
    if anchor_ids.is_empty() {
        return Ok(());
    }
    let anchor_rows = overlap_rows_by_ids(conn, &anchor_ids).await?;
    let anchor_set: HashSet<Uuid> = anchor_ids.iter().copied().collect();
    let early: Vec<EarlyAnchor> = anchor_rows
        .iter()
        .filter(|row| row.3 < since)
        .map(|row| (row.3, row.4))
        .collect();
    let mut all_rows = anchor_rows;
    if let Some(min_start) = early.iter().map(|(started, _)| *started).min() {
        let max_end = if early.iter().any(|(_, finished)| finished.is_none()) {
            None
        } else {
            early.iter().filter_map(|(_, finished)| *finished).max()
        };
        let older_ids =
            overlap_candidate_ids(conn, &keys, &[], min_start, max_end, Some(since)).await?;
        let older_ids: Vec<Uuid> = older_ids
            .into_iter()
            .filter(|id| !anchor_set.contains(id))
            .collect();
        all_rows.extend(overlap_rows_by_ids(conn, &older_ids).await?);
    }
    let runs = build_overlap_runs(conn, all_rows).await?;
    let flags: Vec<(Uuid, bool)> = runs
        .iter()
        .filter(|run| anchor_set.contains(&run.input_command_id))
        .map(|run| {
            let overlapped = runs.iter().any(|other| {
                other.input_command_id != run.input_command_id && overlaps(run, other)
            });
            (run.input_command_id, overlapped)
        })
        .collect();
    if flags.is_empty() {
        return Ok(());
    }
    let all_ids: Vec<Uuid> = flags.iter().map(|(id, _)| *id).collect();
    let true_ids: Vec<Uuid> = flags
        .iter()
        .filter(|(_, overlapped)| *overlapped)
        .map(|(id, _)| *id)
        .collect();
    sqlx::query(
        "update runs
            set overlapped = (input_command_id = any($2::uuid[]))
          where input_command_id = any($1::uuid[])
            and overlapped is distinct from (input_command_id = any($2::uuid[]))",
    )
    .bind(&all_ids)
    .bind(&true_ids)
    .execute(&mut *conn)
    .await?;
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
