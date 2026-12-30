//! Итог делегированной сессии для подписчика: текст события о том, что цель осела.
//!
//! Окно итога начинается с момента взвода подписки. Ответы на секретные вопросы в текст
//! не попадают: о вопросе говорит только `extract_request_summary`.

use std::fmt::{self, Write as _};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgConnection, types::Json};
use uuid::Uuid;

use crate::{
    activity::{Evidence, OWNER_LOST, extract_request_summary},
    requests::RequestKind,
    session_tools::origin::{HubCommit, HubEvent},
    test_summary::{TestFreshness, TestSummary},
};

mod notice;

/// Предел итогового ответа в тексте события.
pub const ANSWER_LIMIT: usize = 8192;
/// Предел всего текста события.
pub const TEXT_LIMIT: usize = 16 * 1024;
const COMMITS_BUDGET: usize = 3 * 1024;
const FILES_BUDGET: usize = 2 * 1024;
const SHORT_FIELD: usize = 200;
const PATH_FIELD: usize = 1024;

/// Ход для итога: команда, длительность, git-факты, рабочее время, итоги тестов, закрыт ли
/// он хабом без конца хода и состояние его исполнения.
type RunRow = (
    Uuid,
    Option<i64>,
    Option<Value>,
    Option<i64>,
    bool,
    Option<Value>,
    bool,
    String,
);

/// Ход без конца: воркер не прислал ни итога, ни расхода, ни фактов git.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unfinished {
    /// Исполнение живо: ход ещё идёт.
    Running,
    /// Исполнение кончилось посреди хода (CLI умер, остановка): хаб закрыл ход сам.
    Interrupted,
    /// Воркер потерял исполнение; ход может вернуться вместе с ним.
    Lost,
}

impl Unfinished {
    fn of(open: bool, forced_close: bool, execution_state: &str) -> Option<Self> {
        if forced_close {
            return Some(Self::Interrupted);
        }
        if !open {
            return None;
        }
        Some(match execution_state {
            "created" | "starting" | "running" | "stopping" => Self::Running,
            "owner_lost" => Self::Lost,
            _ => Self::Interrupted,
        })
    }

    fn word(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Interrupted => "interrupted",
            Self::Lost => "lost",
        }
    }

    fn elapsed(self) -> &'static str {
        match self {
            Self::Running => "running for",
            Self::Interrupted => "interrupted after",
            Self::Lost => "lost after",
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RunGit {
    available: bool,
    head_before: String,
    head_after: String,
    dirty: bool,
    truncated: bool,
    commits: Vec<Commit>,
    files: Vec<File>,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
struct Commit {
    sha: String,
    subject: String,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
struct File {
    path: String,
    status: String,
}

struct Git {
    head_before: String,
    head_after: String,
    dirty: bool,
    truncated: bool,
    /// Свежие первыми, как в `git log`.
    commits: Vec<Commit>,
    files: Vec<File>,
}

type AnswerRow = (Uuid, String, i64, String);

struct Answer {
    block_id: Uuid,
    head: String,
    total_bytes: usize,
    /// Конец того же блока для короткого уведомления, не часть отчёта в ленте.
    tail: String,
}

impl From<AnswerRow> for Answer {
    fn from((block_id, head, total, tail): AnswerRow) -> Self {
        Self {
            block_id,
            head,
            total_bytes: total.max(0) as usize,
            tail,
        }
    }
}

enum Detail {
    None,
    Waiting {
        question: Option<String>,
    },
    Stalled {
        phase: String,
        last_event_at: DateTime<Utc>,
        process_alive: Option<bool>,
        cpu_busy: Option<bool>,
    },
    Failed {
        reason: String,
    },
    QuotaPaused {
        provider: Option<String>,
        window: Option<String>,
        until: Option<DateTime<Utc>>,
    },
    Stopped {
        outcome: String,
    },
}

pub struct SessionSummary {
    pub id: Uuid,
    pub title: String,
    pub harness: String,
    pub model: String,
    state: String,
    /// Все ходы окна, законченные и нет.
    turns: Option<usize>,
    /// Незаконченные ходы окна по порядку: вид и время от начала до сбоя или до сейчас.
    unfinished: Vec<(Unfinished, i64)>,
    /// Вид последнего хода окна, если он не закончился: тогда факты git старше его работы.
    last_unfinished: Option<Unfinished>,
    /// У незаконченного последнего хода есть свои факты git: воркер снял их после смерти CLI.
    last_unfinished_git: bool,
    duration_ms: Option<i64>,
    working_ms: Option<i64>,
    /// `None`, пока расход незаконченного хода неизвестен и законченных ходов нет.
    tokens: Option<(i64, i64)>,
    /// `tokens` — только законченные ходы: расход незаконченного неизвестен.
    tokens_partial: bool,
    git: Option<Git>,
    /// Итоги тестов последнего хода окна: nextest, Playwright, vitest.
    tests: Vec<TestSummary>,
    worktree: Option<(String, String)>,
    /// Взведённые будильники: сколько и когда ближайший. Заметки остаются у владельца.
    alarms: Option<(i64, DateTime<Utc>)>,
    /// Автопинок: сколько толчков получила цель и последние сигналы.
    nudges: Option<i64>,
    nudge_exhausted: bool,
    nudge_signals: Option<String>,
    detail: Detail,
    answer: Option<Answer>,
    /// Ответ хода до толчка: маркер после толчка часто короче содержательного отчёта.
    previous_answer: Option<Answer>,
}

impl fmt::Debug for SessionSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionSummary")
            .field("id", &self.id)
            .field("state", &self.state)
            .field("turns", &self.turns)
            .finish_non_exhaustive()
    }
}

/// Одна строка без переводов строки и не длиннее `max` символов.
fn one_line(text: &str, max: usize) -> String {
    text.chars()
        .take(max)
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect()
}

fn truncate_at_boundary(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn short(sha: &str) -> String {
    sha.chars().take(7).collect()
}

fn aggregate_git(runs: &[Option<Value>]) -> Option<Git> {
    let facts: Vec<RunGit> = runs
        .iter()
        .filter_map(|git| git.clone())
        .filter_map(|value| serde_json::from_value::<RunGit>(value).ok())
        .filter(|git| git.available)
        .collect();
    let last = facts.last()?;
    let head_before = facts
        .iter()
        .map(|git| git.head_before.as_str())
        .find(|head| !head.is_empty())
        .unwrap_or_default()
        .to_owned();
    let mut commits: Vec<Commit> = Vec::new();
    for git in facts.iter().rev() {
        for commit in &git.commits {
            if !commits.iter().any(|seen| seen.sha == commit.sha) {
                commits.push(commit.clone());
            }
        }
    }
    let mut files: Vec<File> = Vec::new();
    for git in &facts {
        for file in &git.files {
            match files.iter_mut().find(|seen| seen.path == file.path) {
                Some(seen) => seen.status.clone_from(&file.status),
                None => files.push(file.clone()),
            }
        }
    }
    Some(Git {
        head_before,
        head_after: last.head_after.clone(),
        dirty: last.dirty,
        truncated: facts.iter().any(|git| git.truncated),
        commits,
        files,
    })
}

/// Коммиты и файлы исполнителя задачи плана: та же сводка ходов, что у итога.
pub(crate) struct PlanGit {
    /// `(sha, subject)`, свежие первыми, без повторов.
    pub(crate) commits: Vec<(String, String)>,
    pub(crate) truncated: bool,
    pub(crate) files_changed: usize,
}

/// Сводка по всем ходам исполнителя; `max_commits` режет список и ставит `truncated`.
pub(crate) fn plan_git(runs: &[Option<Value>], max_commits: usize) -> PlanGit {
    let Some(git) = aggregate_git(runs) else {
        return PlanGit {
            commits: Vec::new(),
            truncated: false,
            files_changed: 0,
        };
    };
    let truncated = git.truncated || git.commits.len() > max_commits;
    PlanGit {
        commits: git
            .commits
            .into_iter()
            .take(max_commits)
            .map(|commit| (commit.sha, commit.subject))
            .collect(),
        truncated,
        files_changed: git.files.len(),
    }
}

/// Граница завершения, удержанная пачкой: идентичность, а не время.
///
/// Часы воркера (`runs.finished_at`) и часы хаба (`blocks.created_at`) идут по-разному,
/// а после переподключения и повтора журнала ответ цели появляется в базе позже
/// завершения хода. Поэтому верхняя граница окна — идентификатор последнего хода
/// (`runs.input_command_id`) и снятая в момент удержания последовательность блоков хаба.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Boundary {
    /// Последний законченный ход, который покрывает удержанный итог.
    pub last_command_id: Uuid,
    /// Команды всех ходов, известных на момент удержания: их ответы входят в итог.
    pub command_ids: Vec<Uuid>,
    /// Наибольший `blocks.created_seq` разговора на момент удержания.
    #[serde(default)]
    pub block_seq: i64,
}

/// Граница по текущей проекции цели: последний ход и последовательность блоков хаба.
/// `None`, если ходов ещё не было: тогда итог строится по прежнему окну подписки.
pub async fn boundary_in_tx(
    conn: &mut PgConnection,
    target_id: Uuid,
) -> Result<Option<Boundary>, sqlx::Error> {
    let command_ids: Vec<Uuid> = sqlx::query_scalar(
        "select input_command_id from runs where conversation_id=$1 order by input_command_id",
    )
    .bind(target_id)
    .fetch_all(&mut *conn)
    .await?;
    let Some(last_command_id) = command_ids.last().copied() else {
        return Ok(None);
    };
    let block_seq: i64 = sqlx::query_scalar(
        "select coalesce(max(created_seq),0)::bigint from blocks where conversation_id=$1",
    )
    .bind(target_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(Some(Boundary {
        last_command_id,
        command_ids,
        block_seq,
    }))
}

/// Собирает итог. `None`, если цели нет у этого владельца.
pub async fn build(
    conn: &mut PgConnection,
    owner_id: Uuid,
    target_id: Uuid,
    state: &str,
    armed_at: Option<DateTime<Utc>>,
) -> Result<Option<SessionSummary>, sqlx::Error> {
    build_bounded(conn, owner_id, target_id, state, armed_at, None).await
}

/// Тот же итог, но не позже удержанной границы: более поздний ход цели не подменяет
/// результат, который пачка уже собрала. Граница — идентичность, время не сравнивается.
pub async fn build_bounded(
    conn: &mut PgConnection,
    owner_id: Uuid,
    target_id: Uuid,
    state: &str,
    armed_at: Option<DateTime<Utc>>,
    boundary: Option<&Boundary>,
) -> Result<Option<SessionSummary>, sqlx::Error> {
    let conversation: Option<(String, String, String, Option<Value>)> = sqlx::query_as(
        "select title,harness,model,worktree from conversations
         where id=$1 and owner_id=$2 and trashed_at is null",
    )
    .bind(target_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((title, harness, model, worktree)) = conversation else {
        return Ok(None);
    };
    // Верхняя граница — идентификатор хода, а не время: часы воркера и хаба расходятся.
    // Нижняя граница окна остаётся моментом взвода подписки: ход, начатый до него и
    // законченный после, всё ещё принадлежит окну.
    // Открытый ход потерянного исполнения тоже ход сессии: воркер может вернуть его, а
    // без него итог `owner_lost` говорит «0 ходов за 0 секунд» после часа работы.
    let runs: Vec<RunRow> = sqlx::query_as(
        "select r.input_command_id,
                coalesce(r.duration_ms,
                  (extract(epoch from (coalesce(r.finished_at,now()) - r.started_at)) * 1000)::bigint),
                r.git,w.working_ms,r.finished_at is null,r.tests,r.forced_close,
                coalesce((select e.state from executions e where e.id=r.execution_id),'')
         from runs r
         left join run_working w on w.input_command_id=r.input_command_id
         where r.conversation_id=$1
           and not exists(select 1 from inputs i where i.command_id=r.input_command_id
                           and canterlot_rewound_input(i.conversation_id,i.feed_seq) is not null)
           and (($3::uuid[] is not null and r.input_command_id = any($3))
                or ($3::uuid[] is null
                    and ($4::uuid is null or r.input_command_id <= $4)))
           and ((r.finished_at is not null
                 and ($2::timestamptz is null or r.finished_at >= $2))
                or (r.finished_at is null
                    and $4::uuid is null
                    and exists(select 1 from executions e where e.id=r.execution_id
                               and e.state in ('created','starting','running','stopping',
                                               'owner_lost'))))
         order by coalesce(r.finished_at,r.started_at),r.started_at,r.input_command_id",
    )
    .bind(target_id)
    .bind(armed_at)
    .bind(boundary.map(|boundary| boundary.command_ids.as_slice()))
    .bind(boundary.map(|boundary| boundary.last_command_id))
    .fetch_all(&mut *conn)
    .await?;
    let run_ids: Vec<Uuid> = runs.iter().map(|run| run.0).collect();
    // Раздел итога — про последний ход окна; у хода без прогонов он пуст.
    let tests: Vec<TestSummary> = runs
        .last()
        .and_then(|run| run.5.clone())
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    // Расход по ходам: у законченного хода без строк он нулевой, у незаконченного — неизвестен.
    let usage: Vec<(Uuid, i64, i64)> = sqlx::query_as(
        "select input_command_id,coalesce(sum(input_tokens),0)::bigint,
                coalesce(sum(output_tokens),0)::bigint
         from run_model_usage where input_command_id = any($1) group by input_command_id",
    )
    .bind(&run_ids)
    .fetch_all(&mut *conn)
    .await?;
    let ends: Vec<Option<Unfinished>> = runs
        .iter()
        .map(|run| Unfinished::of(run.4, run.6, &run.7))
        .collect();
    let finished_turns = ends.iter().filter(|end| end.is_none()).count();
    let (mut tokens_in, mut tokens_out, mut usage_unknown) = (0_i64, 0_i64, false);
    for (run, end) in runs.iter().zip(&ends) {
        match usage.iter().find(|(id, _, _)| *id == run.0) {
            Some((_, input, output)) => {
                tokens_in += input;
                tokens_out += output;
            }
            None if end.is_some() => usage_unknown = true,
            None => {}
        }
    }
    let unfinished: Vec<(Unfinished, i64)> = runs
        .iter()
        .zip(&ends)
        .filter_map(|(run, end)| end.map(|end| (end, run.1.unwrap_or(0))))
        .collect();
    let last_unfinished = ends.last().copied().flatten();
    let last_unfinished_git = last_unfinished.is_some()
        && runs
            .last()
            .and_then(|run| run.2.clone())
            .and_then(|value| serde_json::from_value::<RunGit>(value).ok())
            .is_some_and(|git| git.available);
    // Удержанный итог снят в момент, когда цель уже устоялась: идущего хода в нём нет.
    let active = if boundary.is_some() {
        false
    } else {
        sqlx::query_scalar(
            "select exists(select 1 from executions where conversation_id=$1
                           and state in ('created','starting','running','stopping'))",
        )
        .bind(target_id)
        .fetch_one(&mut *conn)
        .await?
    };
    // У незаконченного хода расход не записан: показываем «unknown» или расход законченных
    // ходов с оговоркой, а не нули.
    let (turns, tokens) = if runs.is_empty() && active {
        (None, None)
    } else {
        (
            Some(runs.len()),
            (!usage_unknown || finished_turns > 0).then_some((tokens_in, tokens_out)),
        )
    };
    let tokens_partial = usage_unknown && tokens.is_some();
    let git_values: Vec<Option<Value>> = runs.iter().map(|run| run.2.clone()).collect();
    let mut git = aggregate_git(&git_values);
    if git.is_none() {
        let previous: Option<Value> = sqlx::query_scalar(
            "select git from runs where conversation_id=$1 and git is not null
             and git->>'available' = 'true'
             and ($2::uuid[] is null or input_command_id = any($2))
             order by started_at desc limit 1",
        )
        .bind(target_id)
        .bind(boundary.map(|boundary| boundary.command_ids.as_slice()))
        .fetch_optional(&mut *conn)
        .await?;
        git = aggregate_git(&[previous]);
    }
    // Ответ удержанного итога — по идентичности хода или по последовательности блоков хаба,
    // снятой при удержании. Без границы действует прежнее окно подписки.
    let answer: Option<AnswerRow> = if let Some(boundary) = boundary {
        sqlx::query_as(
            "select block_id,left(content,$5::int),octet_length(content)::bigint,right(content,$6::int) from blocks
                 where conversation_id=$1 and kind='text' and parent_block_id is null
                   and btrim(content) <> '' and canterlot_rewound_block(block_id) is null
                   and (input_command_id = any($3)
                        or (coalesce(created_seq,0) <= $4
                            and ($2::timestamptz is null or created_at >= $2)))
                 order by created_seq desc,created_at desc limit 1",
        )
        .bind(target_id)
        .bind(armed_at)
        .bind(&boundary.command_ids)
        .bind(boundary.block_seq)
        .bind(ANSWER_LIMIT as i32)
        .bind(notice::LIMIT as i32)
        .fetch_optional(&mut *conn)
        .await?
    } else {
        sqlx::query_as(
            "select block_id,left(content,$4::int),octet_length(content)::bigint,right(content,$5::int) from blocks
                 where conversation_id=$1 and kind='text' and parent_block_id is null
                   and btrim(content) <> '' and canterlot_rewound_block(block_id) is null
                   and (input_command_id = any($2)
                        or ($3::timestamptz is not null and created_at >= $3))
                 order by created_seq desc,created_at desc limit 1",
        )
        .bind(target_id)
        .bind(&run_ids)
        .bind(armed_at)
        .bind(ANSWER_LIMIT as i32)
        .bind(notice::LIMIT as i32)
        .fetch_optional(&mut *conn)
        .await?
    };
    let (alarm_count, alarm_next): (i64, Option<DateTime<Utc>>) = sqlx::query_as(
        "select count(*)::bigint,min(coalesce(fire_at,deadline_at))
         from alarms where conversation_id=$1 and state='armed'",
    )
    .bind(target_id)
    .fetch_one(&mut *conn)
    .await?;
    let answer = answer.map(Answer::from);
    // Автопинок: число толчков и последние сигналы видны и обычному итогу, и пачке.
    let nudge_rule: Option<(i32, String)> =
        sqlx::query_as("select total,state from nudge_rules where conversation_id=$1")
            .bind(target_id)
            .fetch_optional(&mut *conn)
            .await?;
    let nudges = nudge_rule
        .as_ref()
        .map(|(total, _)| i64::from(*total))
        .filter(|total| *total > 0);
    let nudge_exhausted = nudge_rule
        .as_ref()
        .is_some_and(|(_, state)| state == "exhausted");
    let nudge_signals: Option<String> = sqlx::query_scalar(
        "select signals from nudge_events where conversation_id=$1
         order by at desc,id desc limit 1",
    )
    .bind(target_id)
    .fetch_optional(&mut *conn)
    .await?
    .and_then(|value: Value| {
        serde_json::from_value::<crate::session_tools::nudge::Signals>(value).ok()
    })
    .map(|signals| signals.text())
    .filter(|text| !text.is_empty());
    // §4.4: после толчка ответ часто сводится к маркеру. Тогда показываем последний
    // содержательный ответ до толчка в том же окне итога.
    let previous_answer = match (&answer, nudges) {
        (Some(latest), Some(_)) if latest.total_bytes < 512 => {
            let commands: &[Uuid] = boundary
                .map(|boundary| boundary.command_ids.as_slice())
                .unwrap_or(run_ids.as_slice());
            let query = format!(
                "select block_id,left(content,$5::int),octet_length(content)::bigint,right(content,$6::int) from blocks
                 where conversation_id=$1 and kind='text' and parent_block_id is null
                   and {} and btrim(content) <> '' and block_id<>$2
                   and canterlot_rewound_block(block_id) is null
                   and octet_length(content)>=512
                   and (input_command_id = any($3)
                        or ($4::timestamptz is not null and created_at >= $4))
                 order by created_seq desc,created_at desc limit 1",
                crate::agents::main_agent_filter("agent")
            );
            sqlx::query_as::<_, AnswerRow>(sqlx::AssertSqlSafe(query))
                .bind(target_id)
                .bind(latest.block_id)
                .bind(commands)
                .bind(armed_at)
                .bind(ANSWER_LIMIT as i32)
                .bind(notice::LIMIT as i32)
                .fetch_optional(&mut *conn)
                .await?
                .map(Answer::from)
        }
        _ => None,
    };
    let detail = detail(conn, target_id, state).await?;
    let worktree = worktree.and_then(|value| {
        if matches!(
            value.get("state").and_then(Value::as_str),
            Some("removing" | "removed")
        ) {
            return None;
        }
        let path = value.get("path")?.as_str()?;
        let branch = value.get("branch")?.as_str()?;
        Some((one_line(path, PATH_FIELD), one_line(branch, SHORT_FIELD)))
    });
    Ok(Some(SessionSummary {
        id: target_id,
        title: one_line(&title, SHORT_FIELD),
        harness: one_line(&harness, SHORT_FIELD),
        model: one_line(&model, SHORT_FIELD),
        state: state.to_owned(),
        turns,
        unfinished,
        last_unfinished,
        last_unfinished_git,
        duration_ms: if turns.is_some() {
            Some(runs.iter().filter_map(|run| run.1).sum())
        } else {
            None
        },
        working_ms: if turns.is_some() {
            Some(runs.iter().filter_map(|run| run.3).sum())
        } else {
            None
        },
        tokens,
        tokens_partial,
        git,
        tests,
        worktree,
        alarms: alarm_next.map(|next| (alarm_count, next)),
        nudges,
        nudge_exhausted,
        nudge_signals,
        detail,
        answer,
        previous_answer,
    }))
}

/// Подробности состояния берутся из проекции, только если она всё ещё в этом состоянии.
async fn detail(
    conn: &mut PgConnection,
    target_id: Uuid,
    state: &str,
) -> Result<Detail, sqlx::Error> {
    let derived: Option<(String, Json<Evidence>)> = sqlx::query_as(
        "select activity_state,activity_evidence from conversation_derived where conversation_id=$1",
    )
    .bind(target_id)
    .fetch_optional(&mut *conn)
    .await
    .or_else(|error| match error {
        // Доказательство из старой версии может не разбираться: итог обходится без него.
        sqlx::Error::ColumnDecode { .. } => Ok(None),
        other => Err(other),
    })?;
    let evidence = derived
        .filter(|(current, _)| current == state)
        .map(|(_, Json(evidence))| evidence);
    Ok(match (state, evidence) {
        ("waiting_for_user", _) => Detail::Waiting {
            question: open_question(conn, target_id).await?,
        },
        (
            "stalled",
            Some(Evidence::Stalled {
                last_event_at,
                phase,
                process_alive,
                cpu_busy,
                ..
            }),
        ) => Detail::Stalled {
            phase: one_line(&phase, SHORT_FIELD),
            last_event_at,
            process_alive,
            cpu_busy,
        },
        ("failed", Some(Evidence::Failed { reason })) => Detail::Failed {
            reason: one_line(&reason, SHORT_FIELD),
        },
        (
            "quota_paused",
            Some(Evidence::QuotaPaused {
                provider,
                window,
                until,
                ..
            }),
        ) => Detail::QuotaPaused {
            provider: provider.map(|value| one_line(&value, SHORT_FIELD)),
            window: window.map(|value| one_line(&value, SHORT_FIELD)),
            until,
        },
        ("stopped", Some(Evidence::Stopped { outcome })) => Detail::Stopped {
            outcome: one_line(&outcome, SHORT_FIELD),
        },
        _ => Detail::None,
    })
}

/// Первое открытое обращение к владельцу, только в виде `extract_request_summary`.
async fn open_question(
    conn: &mut PgConnection,
    target_id: Uuid,
) -> Result<Option<String>, sqlx::Error> {
    let rows: Vec<(String, Value)> = sqlx::query_as(
        "select r.kind,r.request_payload from requests r join executions e on e.id=r.execution_id
         where r.conversation_id=$1 and r.state='open' and r.kind not in ('spawn_approval', 'settings_change', 'cloud_window', 'release_change')
           and e.state not in ('stopped','failed','owner_lost')
         order by r.created_at asc limit 1",
    )
    .bind(target_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.first().and_then(|(kind, payload)| {
        let kind = kind.parse().unwrap_or(RequestKind::Question);
        extract_request_summary(kind, payload).map(|summary| one_line(&summary, SHORT_FIELD))
    }))
}

fn duration(ms: i64) -> String {
    let secs = ms.max(0) / 1000;
    let (hours, minutes, seconds) = (secs / 3600, secs % 3600 / 60, secs % 60);
    if hours > 0 {
        format!("{hours}h{minutes:02}m{seconds:02}s")
    } else if minutes > 0 {
        format!("{minutes}m{seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

fn yes_no(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    }
}

fn instant(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Строки списка, пока они помещаются в бюджет; остаток сводится в одну строку.
fn list(lines: impl ExactSizeIterator<Item = String>, budget: usize, noun: &str) -> String {
    let total = lines.len();
    let (mut out, mut shown) = (String::new(), 0);
    for line in lines {
        if out.len() + line.len() + 1 > budget {
            break;
        }
        out.push_str(&line);
        out.push('\n');
        shown += 1;
    }
    if shown < total {
        let _ = writeln!(out, "... and {} more {noun}", total - shown);
    }
    out
}

/// `unfinished` — вид последнего хода окна, если он не закончился: факты git воркер
/// снимает на конце хода, поэтому работа такого хода в них не попала. Исключение —
/// `unfinished_git`: воркер пережил CLI и снял факты оборванного хода после его смерти.
fn git_section(
    git: Option<&Git>,
    worktree: Option<&(String, String)>,
    unfinished: Option<Unfinished>,
    unfinished_git: bool,
) -> String {
    let Some(git) = git else {
        return match (worktree, unfinished) {
            (None, _) => "Git: unavailable\n".to_owned(),
            (Some(_), None) => "Git: no finished turn yet.\n".to_owned(),
            (Some(_), Some(Unfinished::Running)) => {
                "Git: unknown until the running turn ends; its work may be in the worktree.\n"
                    .to_owned()
            }
            (Some(_), Some(end)) => format!(
                "Git: unknown: the {} turn never reported git facts; its work may be in the worktree.\n",
                end.word()
            ),
        };
    };
    let mut out = String::new();
    let after = short(&git.head_after);
    let moved = !git.head_before.is_empty() && git.head_before != git.head_after;
    let head = if moved {
        format!("HEAD {} -> {after}", short(&git.head_before))
    } else {
        format!("HEAD {after}")
    };
    let count = git.commits.len();
    if count > 0 {
        let noun = if count == 1 { "commit" } else { "commits" };
        let _ = writeln!(out, "{head}, {count} {noun}:");
        out.push_str(&list(
            git.commits.iter().map(|commit| {
                format!(
                    "- {} {}",
                    short(&commit.sha),
                    one_line(&commit.subject, SHORT_FIELD + 56)
                )
            }),
            COMMITS_BUDGET,
            "commits",
        ));
    } else if moved {
        let _ = writeln!(out, "{head}.");
    } else {
        let _ = writeln!(out, "{head}, no new commits.");
    }
    if git.files.is_empty() {
        out.push_str("Changed files: none\n");
    } else {
        let _ = writeln!(out, "Changed files ({}):", git.files.len());
        out.push_str(&list(
            git.files.iter().map(|file| {
                format!(
                    "{} {}",
                    one_line(&file.status, 4),
                    one_line(&file.path, PATH_FIELD)
                )
            }),
            FILES_BUDGET,
            "files",
        ));
    }
    if git.truncated {
        out.push_str("Git facts were truncated.\n");
    }
    let _ = writeln!(
        out,
        "Uncommitted changes: {}",
        if git.dirty { "yes" } else { "no" }
    );
    match unfinished {
        Some(end) if unfinished_git => {
            let _ = writeln!(
                out,
                "Git facts include the {} turn, read after its CLI stopped.",
                end.word()
            );
        }
        Some(end) => {
            let _ = writeln!(
                out,
                "Git facts are from the last finished turn; the {} turn may have changed more.",
                end.word()
            );
        }
        None => {}
    }
    out
}

/// Строка ходов. Без незаконченных ходов она прежняя; иначе законченные и незаконченные
/// названы отдельно, чтобы сбой после часа работы не читался как сбой на старте.
fn turns_line(summary: &SessionSummary) -> String {
    let tokens = match summary.tokens {
        None => "unknown".to_owned(),
        Some((input, output)) if summary.tokens_partial => {
            format!("{input}/{output} in finished turns")
        }
        Some((input, output)) => format!("{input}/{output}"),
    };
    let duration_text = summary
        .duration_ms
        .map_or_else(|| "unknown".to_owned(), duration);
    if summary.unfinished.is_empty() {
        let turns = summary
            .turns
            .map_or_else(|| "unknown".to_owned(), |turns| turns.to_string());
        return format!("Turns: {turns}, duration {duration_text}, tokens in/out {tokens}.\n");
    }
    let mut kinds: Vec<(Unfinished, usize, i64)> = Vec::new();
    for (end, elapsed_ms) in &summary.unfinished {
        match kinds.iter_mut().find(|(kind, _, _)| kind == end) {
            Some((_, count, total)) => {
                *count += 1;
                *total += elapsed_ms;
            }
            None => kinds.push((*end, 1, *elapsed_ms)),
        }
    }
    let parts: Vec<String> = kinds
        .iter()
        .map(|(end, count, total)| format!("{count} {} {}", end.elapsed(), duration(*total)))
        .collect();
    let finished = summary.turns.unwrap_or(0) - summary.unfinished.len();
    // Без законченных ходов общая длительность совпадает со временем незаконченного.
    let totals = if finished > 0 {
        format!("duration {duration_text}, tokens in/out {tokens}")
    } else {
        format!("tokens in/out {tokens}")
    };
    format!(
        "Turns: {finished} finished, {}; {totals}.\n",
        parts.join(", ")
    )
}

fn tool_label(tool: &str) -> &str {
    match tool {
        "playwright" => "Playwright",
        other => other,
    }
}

fn tests_section(tests: &[TestSummary]) -> String {
    if tests.is_empty() {
        return String::new();
    }
    let mut out = String::from("Tests:\n");
    for test in tests {
        let mut parts = vec![format!("{} passed", test.passed)];
        if test.failed > 0 {
            parts.push(format!("{} failed", test.failed));
        }
        if test.flaky > 0 {
            parts.push(format!("{} flaky", test.flaky));
        }
        if test.skipped > 0 {
            parts.push(format!("{} skipped", test.skipped));
        }
        if test.did_not_run > 0 {
            parts.push(format!("{} did not run", test.did_not_run));
        }
        if test.timed_out > 0 {
            parts.push(format!("{} timed out", test.timed_out));
        }
        if let Some(duration_ms) = test.duration_ms {
            parts.push(duration(duration_ms));
        }
        match test.freshness {
            TestFreshness::Fresh => parts.push("after the last commit".to_owned()),
            TestFreshness::Stale => {
                if let Some(sha) = &test.stale_before {
                    parts.push(format!("stale (before commit {sha})"));
                }
            }
            TestFreshness::Unknown => {}
        }
        let _ = writeln!(out, "  {}: {}", tool_label(&test.tool), parts.join(", "));
    }
    out
}

fn detail_section(detail: &Detail) -> String {
    match detail {
        Detail::None => String::new(),
        Detail::Waiting { question } => {
            let mut out = String::new();
            if let Some(question) = question {
                let _ = writeln!(out, "Question: {question}");
            }
            out.push_str("The owner answers in the app; do not answer for them.\n");
            out
        }
        Detail::Stalled {
            phase,
            last_event_at,
            process_alive,
            cpu_busy,
        } => format!(
            "Phase: {phase}. Last event: {}.\nProcess alive: {}. CPU busy: {}.\n",
            instant(*last_event_at),
            yes_no(*process_alive),
            yes_no(*cpu_busy)
        ),
        Detail::Failed { reason } if reason == OWNER_LOST => format!(
            "Reason: {reason}. The worker lost this session but may get it back; you stay subscribed.\n"
        ),
        Detail::Failed { reason } => format!("Reason: {reason}.\n"),
        Detail::QuotaPaused {
            provider,
            window,
            until,
        } => format!(
            "Provider: {}. Window: {}. Until: {}.\n",
            provider.as_deref().unwrap_or("unknown"),
            window.as_deref().unwrap_or("unknown"),
            until.map_or_else(|| "unknown".to_owned(), instant)
        ),
        Detail::Stopped { outcome } if outcome == MACHINE_SHUTDOWN => format!(
            "Outcome: {outcome}. The machine was shutting down, so canterlot stopped the session; a message continues it once the machine is back.\n"
        ),
        Detail::Stopped { outcome } => format!("Outcome: {outcome}.\n"),
    }
}

/// Остановка перед выключением машины: сессию продолжает следующее сообщение, владелец
/// для этого не нужен (`hibernate::wake_in_tx`).
const MACHINE_SHUTDOWN: &str = "machine_shutdown";

fn footer(state: &str, detail: &Detail) -> Option<&'static str> {
    if matches!(detail, Detail::Failed { reason } if reason == OWNER_LOST) {
        return Some(
            "Next: wait for the next [canterlot] message, or session_accept to give up on it.",
        );
    }
    if matches!(detail, Detail::Stopped { outcome } if outcome == MACHINE_SHUTDOWN) {
        return Some(
            "Next: session_send continues it after the machine boots, or session_accept to clean up.",
        );
    }
    match state {
        "idle" => Some(
            "Next: read the result, then call session_accept to clean up, or session_send to continue.",
        ),
        "stalled" => Some("Next: session_inspect to look closer, or session_send to nudge it."),
        "failed" => Some(
            "Next: session_inspect for details, or session_accept to clean up. It runs again only when the owner resumes it: session_send just queues a message until then.",
        ),
        "stopped" => Some(
            "Next: session_accept to clean up. It runs again only when the owner resumes it: session_send just queues a message until then.",
        ),
        _ => None,
    }
}

pub fn render(summary: &SessionSummary) -> String {
    render_bounded(summary, TEXT_LIMIT)
}

/// Полный итог с ограничением длины. Для очереди подписчика есть отдельный короткий текст.
pub fn render_bounded(summary: &SessionSummary, limit: usize) -> String {
    let mut head = format!(
        "[canterlot] Session \"{}\" (id {}, {}, model {}) is now {}.\n",
        summary.title, summary.id, summary.harness, summary.model, summary.state
    );
    head.push_str(&detail_section(&summary.detail));
    head.push_str(&turns_line(summary));
    if let Some((count, next)) = summary.alarms {
        let _ = writeln!(
            head,
            "Alarms: {count} armed, next at {}.",
            next.format("%Y-%m-%d %H:%M UTC")
        );
    }
    if let Some(nudges) = summary.nudges {
        let noun = if nudges == 1 { "nudge" } else { "nudges" };
        let signals = summary
            .nudge_signals
            .as_deref()
            .map_or(String::new(), |text| format!("; last signals: {text}"));
        if summary.nudge_exhausted {
            let _ = writeln!(
                head,
                "Auto-nudge gave up after {nudges} {noun}: the limit of nudges in a row without real progress was reached{signals}."
            );
        } else {
            let _ = writeln!(head, "Auto-nudge: {nudges} {noun}{signals}.");
        }
    }
    head.push_str(&git_section(
        summary.git.as_ref(),
        summary.worktree.as_ref(),
        summary.last_unfinished,
        summary.last_unfinished_git,
    ));
    head.push_str(&tests_section(&summary.tests));
    if let Some((path, branch)) = &summary.worktree {
        let _ = writeln!(head, "Worktree: {path}, branch {branch}.");
    }
    let tail = footer(&summary.state, &summary.detail)
        .map_or_else(String::new, |text| format!("\n{text}"));
    let label = match summary.state.as_str() {
        "idle" | "failed" | "stopped" => "Final answer",
        _ => "Last message",
    };
    let mut out = head;
    match &summary.answer {
        None if label == "Final answer" => out.push_str("Final answer: none.\n"),
        None => {}
        Some(answer) => {
            // Заголовок ответа и разделитель перед подвалом входят в общий предел.
            let reserved = out.len() + tail.len() + label.len() + 160;
            let budget = ANSWER_LIMIT.min(limit.saturating_sub(reserved));
            let kept = truncate_at_boundary(&answer.head, budget);
            if answer.total_bytes > kept.len() {
                let _ = writeln!(
                    out,
                    "{label} (truncated to {kept_bytes} bytes of {}; session_inspect with block_id {} and offset {kept_bytes} reads on):",
                    answer.total_bytes,
                    answer.block_id,
                    kept_bytes = kept.len(),
                );
                out.push_str(kept);
            } else {
                let _ = writeln!(out, "{label}:");
                out.push_str(kept.trim_end());
            }
            out.push('\n');
        }
    }
    if let Some(previous) = &summary.previous_answer {
        let budget = limit.saturating_sub(out.len() + tail.len() + 200);
        if budget > 200 {
            let kept = truncate_at_boundary(&previous.head, budget);
            let _ = writeln!(
                out,
                "Answer before the nudges ({kept_bytes} of {} bytes; session_inspect with block_id {} and offset {kept_bytes} reads on):",
                previous.total_bytes,
                previous.block_id,
                kept_bytes = kept.len()
            );
            out.push_str(kept.trim_end());
            out.push('\n');
        }
    }
    out.push_str(&tail);
    let end = truncate_at_boundary(out.trim_end(), limit).len();
    out.truncate(end);
    out
}

impl SessionSummary {
    /// Факты для ленты владельца не зависят от сокращения уведомления.
    pub fn hub_event(&self) -> HubEvent {
        let kind = match self.state.as_str() {
            "idle" => "session_result",
            "waiting_for_user" => "asked",
            "stalled" => "stalled",
            "failed" => "failed",
            "quota_paused" => "quota_paused",
            "stopped" => "stopped",
            _ => "session_result",
        };
        let mut event = HubEvent {
            kind: kind.to_owned(),
            state: Some(self.state.clone()),
            session_id: Some(self.id),
            turns: self.turns.map(|turns| turns as i64),
            duration_ms: self.duration_ms,
            working_ms: self.working_ms,
            // Расход только законченных ходов — не расход сессии: лента его не получает.
            tokens_in: self
                .tokens
                .filter(|_| !self.tokens_partial)
                .map(|(input, _)| input),
            tokens_out: self
                .tokens
                .filter(|_| !self.tokens_partial)
                .map(|(_, output)| output),
            commits: self.git.as_ref().map(|git| {
                git.commits
                    .iter()
                    .map(|commit| HubCommit {
                        sha: short(&commit.sha),
                        title: one_line(&commit.subject, SHORT_FIELD),
                    })
                    .collect()
            }),
            changed_files: self.git.as_ref().map(|git| git.files.len() as i64),
            tests: (!self.tests.is_empty()).then(|| self.tests.clone()),
            nudges: self.nudges,
            nudge_exhausted: self.nudge_exhausted.then_some(true),
            ..HubEvent::default()
        };
        if let Some(answer) = &self.answer {
            event.answer = Some(answer.head.clone());
            event.answer_bytes = Some(answer.total_bytes as i64);
            event.answer_block_id = Some(answer.block_id);
        }
        match &self.detail {
            Detail::Waiting { question } => event.question.clone_from(question),
            Detail::Stalled {
                phase,
                last_event_at,
                process_alive,
                cpu_busy,
            } => {
                event.phase = Some(phase.clone());
                event.last_event_at = Some(*last_event_at);
                event.process_alive = *process_alive;
                event.cpu_busy = *cpu_busy;
            }
            Detail::Failed { reason } => event.reason = Some(reason.clone()),
            Detail::QuotaPaused {
                provider,
                window,
                until,
            } => {
                event.provider.clone_from(provider);
                event.window.clone_from(window);
                event.until = *until;
                event.resets_at = *until;
            }
            Detail::Stopped { outcome } => event.outcome = Some(outcome.clone()),
            Detail::None => {}
        }
        event
    }
}

/// Предупреждение «простаивает с фоном»: сессия не работает, но и не осела, потому что
/// фоновая задача ещё идёт. Это не итог, слова `is now idle` здесь нет.
pub fn idle_background_text(
    title: &str,
    id: Uuid,
    harness: &str,
    model: &str,
    minutes: i64,
    jobs: u32,
) -> String {
    let noun = if jobs == 1 { "job" } else { "jobs" };
    format!(
        "[canterlot] Session \"{}\" (id {id}, {}, model {}) has been idle for {minutes} min with {jobs} background {noun} still running; it is not doing anything until it gets a new input. Check its background job or send it a message.\n\
         This is not a result: you stay subscribed and still get the final report when the session settles.\n\
         Next: session_inspect to see the background job, or session_send to wake the session and have it check or stop the job.",
        one_line(title, SHORT_FIELD),
        one_line(harness, SHORT_FIELD),
        one_line(model, SHORT_FIELD),
    )
}

/// Текст события для подписчика; `None`, если цели уже нет.
pub async fn event_text(
    conn: &mut PgConnection,
    owner_id: Uuid,
    target_id: Uuid,
    state: &str,
    armed_at: Option<DateTime<Utc>>,
) -> Result<Option<String>, sqlx::Error> {
    Ok(build(conn, owner_id, target_id, state, armed_at)
        .await?
        .map(|summary| render(&summary)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test(tool: &str, passed: u32, failed: u32, skipped: u32, duration_ms: i64) -> TestSummary {
        TestSummary {
            tool: tool.to_owned(),
            passed,
            failed,
            flaky: 0,
            skipped,
            did_not_run: 0,
            timed_out: 0,
            duration_ms: Some(duration_ms),
            ran_at: DateTime::from_timestamp_millis(0).unwrap(),
            freshness: TestFreshness::Unknown,
            stale_before: None,
        }
    }

    #[test]
    fn tests_section_names_every_tool_once() {
        let mut nextest = test("nextest", 3944, 2, 54, 195_000);
        nextest.flaky = 3;
        nextest.timed_out = 1;
        nextest.freshness = TestFreshness::Fresh;
        let mut playwright = test("playwright", 32, 0, 0, 38_000);
        playwright.freshness = TestFreshness::Stale;
        playwright.stale_before = Some("14e6bd2".into());
        let mut vitest = test("vitest", 1504, 3, 0, 12_000);
        vitest.did_not_run = 2;
        vitest.freshness = TestFreshness::Fresh;
        let section = tests_section(&[nextest, playwright, vitest]);
        assert_eq!(
            section,
            "Tests:\n\
             \x20 nextest: 3944 passed, 2 failed, 3 flaky, 54 skipped, 1 timed out, 3m15s, after the last commit\n\
             \x20 Playwright: 32 passed, 38s, stale (before commit 14e6bd2)\n\
             \x20 vitest: 1504 passed, 3 failed, 2 did not run, 12s, after the last commit\n"
        );
    }

    #[test]
    fn unknown_freshness_has_no_commit_marker() {
        let section = tests_section(&[test("vitest", 5, 0, 0, 1_000)]);
        assert_eq!(section, "Tests:\n  vitest: 5 passed, 1s\n");
    }

    #[test]
    fn no_tests_means_no_section() {
        assert_eq!(tests_section(&[]), "");
    }
}
