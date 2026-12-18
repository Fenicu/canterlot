//! Подсказка следующего сообщения в основном ответе: историческая проекция и явная
//! подстановка в пустое поле ввода.
//!
//! Хаб не доверяет ни тексту клиента, ни самому факту метки. Проекция читает закрытый
//! блок, проверяет происхождение хода, контрольную сумму и последнюю строку ответа;
//! подстановка заново перепроверяет согласие, текущий ход, пустое поле и привязку в одной
//! транзакции. Никакого запроса к модели и отправки здесь нет.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{
    drafts::{self, MAX_INLINE_MARKER_BYTES, SuggestionDraftError, SuggestionText},
    suggestion_consent::SUPPORTED_NOTICE_VERSION,
};

const MARKER_OPEN: &str = "⟦next: ";
const MARKER_CLOSE: &str = "⟧";

/// Значение привязки: 64 строчных hex, ровно SHA-256.
const BINDING_BYTES: usize = 64;

/// Предел имени устройства в теле подстановки: то же поле уходит в `draft_changed`.
const MAX_DEVICE_ID_BYTES: usize = 128;

/// Отказ проекции или подстановки. Текста подсказки и черновика в ошибке нет.
#[derive(Debug)]
pub enum InlineSuggestionError {
    /// Разговор или блок не принадлежат владельцу.
    NotFound,
    /// Тело запроса не проходит форму.
    Invalid,
    /// Предложение устарело, не подходит по происхождению или поле уже занято.
    Unavailable,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for InlineSuggestionError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

/// Происхождение проверенного предложения: только идентификаторы и ревизии, без текста.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct InlineSuggestionSource {
    pub block_id: Uuid,
    pub block_revision: i64,
    pub execution_id: Uuid,
    pub execution_generation: i64,
    pub input_command_id: Uuid,
    pub input_id: Uuid,
    /// Подтверждённая воркером ревизия согласия, с которой ответ получил инструкцию.
    pub consent_revision: i64,
}

/// Проверенная терминальная фраза и её байтовые границы в тексте блока.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct InlineSuggestionText {
    pub text: String,
    /// Смещение начала фразы в тексте блока, в байтах UTF-8.
    pub start: i64,
    /// Смещение конца фразы (не включая закрывающую скобку), в байтах UTF-8.
    pub end: i64,
    pub source: InlineSuggestionSource,
}

/// Живая привязка к пустому полю ввода: только на текущий успешный ход.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct InlineSuggestionInsert {
    /// Непрозрачный отпечаток происхождения, контрольной суммы, пустого поля и настроек.
    pub binding: String,
    /// Ревизия пустого поля из забора №270.
    pub empty_revision: i64,
    pub source: InlineSuggestionSource,
}

/// Ответ проекции: `suggestion` есть и у выключенного согласия (история), `insert` — только
/// для текущего хода, когда поле пусто и все привязки совпали.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct InlineSuggestionView {
    pub block_id: Uuid,
    pub revision: i64,
    pub suggestion: Option<InlineSuggestionText>,
    pub insert: Option<InlineSuggestionInsert>,
}

/// Закрытая форма подстановки: ни текста, ни модели, ни пути, ни команды.
#[derive(Clone, Debug, Serialize, ToSchema)]
// Атрибут читает `ToSchema`: в схеме он даёт `additionalProperties: false`.
// Разбор идёт через ручной `Deserialize` ниже и принимает только объект.
#[serde(deny_unknown_fields)]
pub struct InsertSuggestion {
    pub block_id: Uuid,
    pub block_revision: i64,
    pub execution_id: Uuid,
    pub execution_generation: i64,
    pub input_command_id: Uuid,
    pub input_id: Uuid,
    pub consent_revision: i64,
    pub empty_revision: i64,
    pub binding: String,
    #[serde(default)]
    pub device_id: Option<String>,
}

impl<'de> Deserialize<'de> for InsertSuggestion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // `serde_json` разбирает структуру и из массива: позиционный набор обошёл бы
        // имена полей, хотя схема требует объект. Принимаем только объект, а закрытую
        // форму оставляем внутренней структуре с `deny_unknown_fields`.
        struct ObjectVisitor;

        impl<'de> serde::de::Visitor<'de> for ObjectVisitor {
            type Value = InsertSuggestion;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("object with inline suggestion binding")
            }

            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Fields {
                    block_id: Uuid,
                    block_revision: i64,
                    execution_id: Uuid,
                    execution_generation: i64,
                    input_command_id: Uuid,
                    input_id: Uuid,
                    consent_revision: i64,
                    empty_revision: i64,
                    binding: String,
                    #[serde(default)]
                    device_id: Option<String>,
                }

                let Fields {
                    block_id,
                    block_revision,
                    execution_id,
                    execution_generation,
                    input_command_id,
                    input_id,
                    consent_revision,
                    empty_revision,
                    binding,
                    device_id,
                } = Fields::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(InsertSuggestion {
                    block_id,
                    block_revision,
                    execution_id,
                    execution_generation,
                    input_command_id,
                    input_id,
                    consent_revision,
                    empty_revision,
                    binding,
                    device_id,
                })
            }
        }

        deserializer.deserialize_map(ObjectVisitor)
    }
}

/// Успех подстановки — обычная ревизия черновика и та же привязка, без текста.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
pub struct InlineSuggestionInserted {
    pub draft_revision: i64,
    pub draft_updated_at: Option<String>,
    pub binding: String,
    pub source: InlineSuggestionSource,
}

#[derive(sqlx::FromRow)]
struct SourceRow {
    block_id: Uuid,
    block_revision: i64,
    created_seq: i64,
    content: String,
    checksum: Option<String>,
    state: String,
    kind: String,
    revision_gap: bool,
    main_assistant_text: bool,
    parent_block_id: Option<Uuid>,
    agent: String,
    inline_suggestion_revision: Option<i64>,
    input_command_id: Option<Uuid>,
    execution_id: Uuid,
    conversation_id: Uuid,
    owner_id: Uuid,
    harness: String,
    side_of: Option<Uuid>,
    parent_conversation_id: Option<Uuid>,
    spawn_depth: i32,
    trashed_at: Option<DateTime<Utc>>,
    model: String,
    effort: String,
    permission_mode: String,
    pending_settings: Value,
    settings_rev: i64,
    guarded: bool,
    generation: i64,
    execution_state: String,
    retired_reason: Option<String>,
    phase: Option<String>,
    owner_stop_requested: bool,
    fresh_fork: bool,
    restart_due: bool,
    hibernate_requested: bool,
    input_id: Option<Uuid>,
    input_seq: Option<i64>,
    input_state: Option<String>,
    direct_owner_input: Option<bool>,
    agent_confirmed_at: Option<DateTime<Utc>>,
    service_note: Option<bool>,
    retry_of: Option<Uuid>,
    origin: Option<Value>,
    run_finished_at: Option<DateTime<Utc>>,
    run_outcome: Option<String>,
    run_conversation_id: Option<Uuid>,
    run_execution_id: Option<Uuid>,
    run_forced_close: Option<bool>,
    run_finish_count: Option<i32>,
    run_last_block_seq: Option<i64>,
    start_payload: Option<Value>,
    last_input_seq: Option<i64>,
    latest_execution_id: Option<Uuid>,
    last_eligible_block: Option<Uuid>,
    run_slot: Option<String>,
    pause_reasons: Option<Value>,
    hold_reasons: Option<Value>,
    queue_closed: Option<bool>,
    open_requests: bool,
    goal: bool,
    pending_live_inputs: bool,
    pending_unproven_inputs: bool,
    rewound: bool,
    rewind_pending: bool,
    steered: bool,
}

fn source_sql() -> String {
    // Метка главного агента одна на весь хаб: свой литерал здесь уже пропускал
    // настоящие сессии с `orchestrator`. Доказанное историческое
    // неподтверждение той же родной сессии живой ход не держит; пауза доставки
    // и все живые вводы ветируют отдельно, как прежде.
    format!(
        r#"
select b.block_id, b.rev as block_revision, b.created_seq, b.content, b.checksum, b.state, b.kind,
       b.revision_gap, b.main_assistant_text, b.parent_block_id, b.agent,
       b.inline_suggestion_revision, b.input_command_id, b.execution_id,
       b.conversation_id,
       c.owner_id, c.harness, c.side_of, c.parent_conversation_id, c.spawn_depth,
       c.trashed_at, c.model, c.effort, c.permission_mode, c.pending_settings,
       c.settings_rev,
       exists(select 1 from guarded_copy_bindings g
               where g.child_conversation_id = c.id) as guarded,
       e.generation, e.state as execution_state, e.retired_reason, e.phase,
       e.owner_stop_requested, e.fresh_fork, e.restart_due, e.hibernate_requested,
       i.id as input_id, i.input_seq, i.state as input_state, i.direct_owner_input,
       i.agent_confirmed_at, i.service_note, i.retry_of, i.origin,
       r.finished_at as run_finished_at, r.outcome as run_outcome,
       r.conversation_id as run_conversation_id, r.execution_id as run_execution_id,
       r.forced_close as run_forced_close, r.finish_count as run_finish_count,
       r.last_block_seq as run_last_block_seq,
       launch.payload as start_payload,
       (select coalesce(max(l.input_seq), 0) from inputs l
         where l.conversation_id = b.conversation_id) as last_input_seq,
       (select e2.id from executions e2
         where e2.conversation_id = b.conversation_id
         order by e2.generation desc limit 1) as latest_execution_id,
       (select b2.block_id from blocks b2
         where b2.conversation_id = b.conversation_id
           and b2.execution_id = b.execution_id
           and b2.input_command_id = b.input_command_id
           and b2.kind = 'text' and b2.state = 'final'
           and b2.parent_block_id is null
           and b2.main_assistant_text and {main_filter}
         order by b2.created_seq desc, b2.block_id desc limit 1) as last_eligible_block,
       q.run_slot, q.pause_reasons, q.hold_reasons, q.closed as queue_closed,
       exists(select 1 from requests rq
               where rq.conversation_id = b.conversation_id
                 and rq.state = 'open') as open_requests,
       exists(select 1 from conversation_goals g2
               where g2.conversation_id = b.conversation_id) as goal,
       exists(select 1 from inputs pending
               where pending.conversation_id = b.conversation_id
                 and pending.state in ('queued', 'dispatched', 'on_machine',
                                       'transmitting')) as pending_live_inputs,
       exists(select 1 from inputs pending
               where pending.conversation_id = b.conversation_id
                 and pending.state = 'acceptance_unconfirmed'
                 and not {historic}) as pending_unproven_inputs,
       canterlot_rewound_block(b.block_id) is not null as rewound,
       exists(select 1 from conversation_rewinds rw
               where rw.conversation_id = b.conversation_id
                 and rw.state in ('pending', 'dispatched')) as rewind_pending,
       exists(select 1 from commands steer
               where steer.kind = 'steer_input'
                 and steer.target_command_id = b.input_command_id) as steered
  from blocks b
  join conversations c on c.id = b.conversation_id
  join executions e on e.id = b.execution_id
  left join inputs i on i.command_id = b.input_command_id
                    and i.conversation_id = b.conversation_id
  left join runs r on r.input_command_id = b.input_command_id
  left join queue_state q on q.conversation_id = b.conversation_id
  left join lateral (
    select cmd.payload from commands cmd
     where cmd.execution_id = e.id and cmd.kind = 'start_execution'
     order by cmd.created_at desc limit 1
  ) launch on true
 where b.block_id = $1 and b.conversation_id = $2 and c.owner_id = $3
"#,
        main_filter = crate::agents::main_agent_filter("b2.agent"),
        historic = crate::hibernate::historic_uncertainty_sql("pending")
    )
}

async fn load_source(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    block_id: Uuid,
) -> Result<Option<SourceRow>, sqlx::Error> {
    let sql = source_sql();
    sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(block_id)
        .bind(conversation_id)
        .bind(owner_id)
        .fetch_optional(conn)
        .await
}

fn supported_harness(harness: &str) -> bool {
    matches!(harness, "pi" | "codex" | "opencode")
}

fn empty_array(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_array)
        .is_some_and(|items| items.is_empty())
}

fn start_revision(source: &SourceRow) -> Option<i64> {
    source
        .start_payload
        .as_ref()?
        .get("inline_suggestion_revision")?
        .as_i64()
}

fn start_field<'a>(source: &'a SourceRow, key: &str) -> Option<&'a str> {
    source.start_payload.as_ref()?.get(key)?.as_str()
}

/// У разговора нет чужой ветки, делегата, охраняемой копии, корзины или неподходящего CLI.
fn ordinary_conversation(source: &SourceRow) -> bool {
    source.owner_id != Uuid::nil()
        && source.side_of.is_none()
        && source.parent_conversation_id.is_none()
        && source.spawn_depth == 0
        && source.trashed_at.is_none()
        && !source.guarded
        && supported_harness(&source.harness)
}

/// Закрытый главный текст с подтверждённой ревизией на успешном обычном ходе владельца.
fn historical_marker(source: &SourceRow) -> Option<Marker> {
    if !ordinary_conversation(source)
        || source.kind != "text"
        || source.state != "final"
        || !source.main_assistant_text
        || source.parent_block_id.is_some()
        || !crate::agents::is_main_agent(&source.agent)
        || source.revision_gap
        || source.retired_reason.is_some()
        || source.rewound
        || source.rewind_pending
        || source.steered
    {
        return None;
    }
    let revision = source.inline_suggestion_revision?;
    if revision <= 0 || start_revision(source) != Some(revision) {
        return None;
    }
    if source.checksum.as_deref() != Some(crate::blocks::checksum(&source.content).as_str()) {
        return None;
    }
    if source.input_state.as_deref() != Some("accepted")
        || source.agent_confirmed_at.is_none()
        || source.direct_owner_input != Some(true)
        || source.service_note != Some(false)
        || source.retry_of.is_some()
        || source.origin.is_some()
        || source.run_finished_at.is_none()
        || source.run_outcome.as_deref() != Some("completed")
        || source.run_conversation_id != Some(source.conversation_id)
        || source.run_execution_id != Some(source.execution_id)
        || source.run_forced_close != Some(false)
        || source.run_finish_count != Some(1)
        || source
            .run_last_block_seq
            .is_none_or(|last| source.created_seq > last)
    {
        return None;
    }
    if source.last_eligible_block != Some(source.block_id) {
        return None;
    }
    let (text, start, end) = terminal_marker(&source.content)?;
    Some(Marker {
        text: SuggestionText::from_marker(text).ok()?,
        start,
        end,
    })
}

/// Текущий живой основной ход: последнее исполнение, последний ввод, свободная очередь,
/// отсутствие запросов, цели, пауз и смены настроек.
fn active_turn(source: &SourceRow) -> bool {
    source.latest_execution_id == Some(source.execution_id)
        && source.execution_state == "running"
        && source.retired_reason.is_none()
        && !source.fresh_fork
        && !source.owner_stop_requested
        && !source.restart_due
        && !source.hibernate_requested
        && !matches!(
            source.phase.as_deref(),
            Some(
                "generating"
                    | "running_tool"
                    | "context_maintenance"
                    | "awaiting_permission"
                    | "awaiting_answer"
            )
        )
        && source.input_seq.is_some()
        && source.input_seq == source.last_input_seq
        && source
            .pending_settings
            .as_object()
            .is_some_and(|settings| settings.is_empty())
        && source.queue_closed == Some(false)
        && source.run_slot.as_deref() == Some("free")
        && empty_array(source.pause_reasons.as_ref())
        && empty_array(source.hold_reasons.as_ref())
        && !source.open_requests
        && !source.goal
        && !source.pending_live_inputs
        && !source.pending_unproven_inputs
        && start_revision(source) == source.inline_suggestion_revision
        && start_field(source, "model") == Some(source.model.as_str())
        && start_field(source, "effort") == Some(source.effort.as_str())
        && start_field(source, "permission_mode")
            == Some(if source.permission_mode.is_empty() {
                "owner"
            } else {
                source.permission_mode.as_str()
            })
}

async fn consent_for(
    conn: &mut PgConnection,
    owner_id: Uuid,
    harness: &str,
    lock: bool,
) -> Result<Option<(bool, i64, Option<i32>)>, sqlx::Error> {
    let sql = if lock {
        "select enabled, revision, notice_version from suggestion_consent
          where owner_id = $1 and harness = $2 for share"
    } else {
        "select enabled, revision, notice_version from suggestion_consent
          where owner_id = $1 and harness = $2"
    };
    sqlx::query_as(sql)
        .bind(owner_id)
        .bind(harness)
        .fetch_optional(conn)
        .await
}

fn consent_allows(source: &SourceRow, consent: Option<(bool, i64, Option<i32>)>) -> bool {
    matches!(
        consent,
        Some((true, revision, Some(notice)))
            if Some(revision) == source.inline_suggestion_revision
                && notice == SUPPORTED_NOTICE_VERSION
    )
}

fn source_ref(source: &SourceRow) -> Option<InlineSuggestionSource> {
    Some(InlineSuggestionSource {
        block_id: source.block_id,
        block_revision: source.block_revision,
        execution_id: source.execution_id,
        execution_generation: source.generation,
        input_command_id: source.input_command_id?,
        input_id: source.input_id?,
        consent_revision: source.inline_suggestion_revision?,
    })
}

fn part(hash: &mut Sha256, value: &[u8]) {
    hash.update((value.len() as u64).to_be_bytes());
    hash.update(value);
}

fn number(hash: &mut Sha256, value: i64) {
    // Каноническая десятичная запись: большие числа JavaScript по пути не участвуют.
    part(hash, value.to_string().as_bytes());
}

/// Непрозрачный отпечаток всех привязок подстановки. Ни текста, ни секретов: текст
/// покрыт контрольной суммой блока, а настройки — своими текущими значениями.
fn binding(source: &SourceRow, empty_revision: i64) -> String {
    let mut hash = Sha256::new();
    part(&mut hash, b"canterlot:inline-suggestion:v1");
    part(&mut hash, source.conversation_id.as_bytes());
    part(&mut hash, source.execution_id.as_bytes());
    number(&mut hash, source.generation);
    if let Some(command) = source.input_command_id {
        part(&mut hash, command.as_bytes());
    }
    if let Some(input) = source.input_id {
        part(&mut hash, input.as_bytes());
    }
    part(&mut hash, source.block_id.as_bytes());
    number(&mut hash, source.block_revision);
    if let Some(revision) = source.inline_suggestion_revision {
        number(&mut hash, revision);
    }
    number(&mut hash, empty_revision);
    number(&mut hash, source.settings_rev);
    part(&mut hash, source.harness.as_bytes());
    part(&mut hash, source.model.as_bytes());
    part(&mut hash, source.effort.as_bytes());
    part(&mut hash, source.permission_mode.as_bytes());
    if let Some(checksum) = source.checksum.as_deref() {
        part(&mut hash, checksum.as_bytes());
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Терминальная метка последней строки: ровно одна пустая строка после непустого текста,
/// фраза без краевых пробелов и перевода строки, без второго маркера и незакрытого
/// ограждённого кода. Возвращает фразу и её байтовые границы в тексте блока.
fn terminal_marker(content: &str) -> Option<(&str, i64, i64)> {
    if content.contains('\0') {
        return None;
    }
    // Один необязательный перевод строки в самом конце; два и больше — уже пустой абзац.
    let content = content.strip_suffix('\n').unwrap_or(content);
    if content.ends_with('\n') {
        return None;
    }
    let split = content.rfind('\n')?;
    let line = &content[split + 1..];
    let phrase = line.strip_prefix(MARKER_OPEN)?.strip_suffix(MARKER_CLOSE)?;
    if phrase.len() > MAX_INLINE_MARKER_BYTES
        || phrase.contains('⟦')
        || phrase.contains('⟧')
        || SuggestionText::from_marker(phrase).is_err()
    {
        return None;
    }
    let head = &content[..split];
    let main = head.strip_suffix('\n')?;
    if main.is_empty()
        || main.trim().is_empty()
        || main.ends_with('\n')
        || main.ends_with('\r')
        || main.contains("⟦next")
        || main.contains("<<<CANTERLOT-")
        || !fences_closed(main)
    {
        return None;
    }
    let start = (split + 1 + MARKER_OPEN.len()) as i64;
    let end = start + phrase.len() as i64;
    Some((phrase, start, end))
}

/// Незакрытое ограждение кода до метки: маркер внутри ``` или ~~~ не считается ответом.
fn fences_closed(main: &str) -> bool {
    let mut open: Option<(char, usize)> = None;
    for line in main.lines() {
        let without_spaces = line.trim_start_matches(' ');
        if line.len() - without_spaces.len() > 3 {
            continue;
        }
        let Some(first) = without_spaces.chars().next() else {
            continue;
        };
        if first != '`' && first != '~' {
            continue;
        }
        let run = without_spaces.chars().take_while(|ch| *ch == first).count();
        if run < 3 {
            continue;
        }
        match open {
            None => open = Some((first, run)),
            Some((opening, length)) if opening == first && run >= length => open = None,
            Some(_) => {}
        }
    }
    open.is_none()
}

fn marker_view(source: &SourceRow, marker: Marker) -> Option<InlineSuggestionView> {
    Some(InlineSuggestionView {
        block_id: source.block_id,
        revision: source.block_revision,
        suggestion: Some(InlineSuggestionText {
            text: marker.text.text().to_owned(),
            start: marker.start,
            end: marker.end,
            source: source_ref(source)?,
        }),
        insert: None,
    })
}

/// Проекция закрытого ответа. `NotFound` — блок не найден у этого владельца в этом
/// разговоре; `suggestion: None` — метки или достоверного происхождения нет.
pub async fn project(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    block_id: Uuid,
    expected_revision: i64,
) -> Result<InlineSuggestionView, InlineSuggestionError> {
    let Some(source) = load_source(conn, owner_id, conversation_id, block_id).await? else {
        return Err(InlineSuggestionError::NotFound);
    };
    if expected_revision < 0 || source.block_revision != expected_revision {
        return Ok(InlineSuggestionView {
            block_id,
            revision: expected_revision,
            suggestion: None,
            insert: None,
        });
    }
    let Some(marker) = historical_marker(&source) else {
        return Ok(InlineSuggestionView {
            block_id,
            revision: expected_revision,
            suggestion: None,
            insert: None,
        });
    };
    let suggestion = marker_view(&source, marker).ok_or(InlineSuggestionError::Unavailable)?;
    let insert = if active_turn(&source) {
        let consent = consent_for(conn, owner_id, &source.harness, false).await?;
        if consent_allows(&source, consent) {
            match drafts::empty_state_in_tx(conn, owner_id, conversation_id).await {
                Ok(Some(empty)) => Some(InlineSuggestionInsert {
                    binding: binding(&source, empty.revision()),
                    empty_revision: empty.revision(),
                    source: source_ref(&source).ok_or(InlineSuggestionError::Unavailable)?,
                }),
                Ok(None) => None,
                Err(SuggestionDraftError::Db(error)) => return Err(error.into()),
                Err(_) => None,
            }
        } else {
            None
        }
    } else {
        None
    };
    Ok(InlineSuggestionView {
        block_id: suggestion.block_id,
        revision: suggestion.revision,
        suggestion: suggestion.suggestion,
        insert,
    })
}

fn invalid_body(body: &InsertSuggestion) -> bool {
    body.block_id.is_nil()
        || body.execution_id.is_nil()
        || body.input_command_id.is_nil()
        || body.input_id.is_nil()
        || body.block_revision < 0
        || body.execution_generation <= 0
        || body.consent_revision <= 0
        || body.empty_revision < 0
        || body.binding.len() != BINDING_BYTES
        || !body
            .binding
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        || body.device_id.as_ref().is_some_and(|device| {
            device.len() > MAX_DEVICE_ID_BYTES || device.chars().any(char::is_control)
        })
}

fn body_matches(source: &SourceRow, body: &InsertSuggestion) -> bool {
    source.block_id == body.block_id
        && source.block_revision == body.block_revision
        && source.execution_id == body.execution_id
        && source.generation == body.execution_generation
        && source.input_command_id == Some(body.input_command_id)
        && source.input_id == Some(body.input_id)
        && source.inline_suggestion_revision == Some(body.consent_revision)
}

fn draft_error(error: SuggestionDraftError) -> InlineSuggestionError {
    match error {
        SuggestionDraftError::Db(error) => InlineSuggestionError::Db(error),
        SuggestionDraftError::Autocommit
        | SuggestionDraftError::InvalidBinding
        | SuggestionDraftError::InvalidText
        | SuggestionDraftError::TooLong
        | SuggestionDraftError::NotEligible
        | SuggestionDraftError::NotEmpty
        | SuggestionDraftError::Stale => InlineSuggestionError::Unavailable,
    }
}

/// Подстановка в пустое поле: очередь, разговор, согласие и забор проверяются в одной
/// транзакции и в общем порядке замков. Текст заново читается из закрытого блока.
pub async fn insert_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    body: InsertSuggestion,
    correlation_id: Uuid,
) -> Result<InlineSuggestionInserted, InlineSuggestionError> {
    if invalid_body(&body) {
        return Err(InlineSuggestionError::Invalid);
    }
    // Чужой разговор не должен даже кратко держать свою очередь под замком.
    let owned: bool = sqlx::query_scalar(
        "select exists(select 1 from conversations where id = $1 and owner_id = $2)",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_one(&mut *conn)
    .await?;
    if !owned {
        return Err(InlineSuggestionError::NotFound);
    }
    // Порядок тот же, что у отправки и отката: сначала очередь, затем строка разговора.
    let queue: Option<(String, Value, Value, bool)> = sqlx::query_as(
        "select run_slot, pause_reasons, hold_reasons, closed from queue_state
          where conversation_id = $1 for update",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((run_slot, pause_reasons, hold_reasons, closed)) = queue else {
        return Err(InlineSuggestionError::NotFound);
    };
    let conversation: Option<(Uuid, Value, i64)> = sqlx::query_as(
        "select id, pending_settings, settings_rev from conversations
          where id = $1 and owner_id = $2 for update",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((_, pending_settings, _)) = conversation else {
        return Err(InlineSuggestionError::NotFound);
    };
    let Some(mut source) = load_source(conn, owner_id, conversation_id, body.block_id).await?
    else {
        return Err(InlineSuggestionError::NotFound);
    };
    // Перечитываем поля, которые могли измениться до взятия замков, из уже закрытой строки.
    source.pending_settings = pending_settings;
    source.run_slot = Some(run_slot);
    source.pause_reasons = Some(pause_reasons);
    source.hold_reasons = Some(hold_reasons);
    source.queue_closed = Some(closed);
    if !body_matches(&source, &body) {
        return Err(InlineSuggestionError::Unavailable);
    }
    let Some(marker) = historical_marker(&source) else {
        return Err(InlineSuggestionError::Unavailable);
    };
    if !active_turn(&source) {
        return Err(InlineSuggestionError::Unavailable);
    }
    let consent = consent_for(conn, owner_id, &source.harness, true).await?;
    if !consent_allows(&source, consent) {
        return Err(InlineSuggestionError::Unavailable);
    }
    let Some(empty) = drafts::empty_state_in_tx(conn, owner_id, conversation_id)
        .await
        .map_err(draft_error)?
    else {
        return Err(InlineSuggestionError::Unavailable);
    };
    if empty.revision() != body.empty_revision || binding(&source, empty.revision()) != body.binding
    {
        return Err(InlineSuggestionError::Unavailable);
    }
    let source_ref = source_ref(&source).ok_or(InlineSuggestionError::Unavailable)?;
    let view = drafts::insert_suggestion_in_tx(
        conn,
        owner_id,
        conversation_id,
        empty,
        &marker.text,
        body.device_id.as_deref(),
        correlation_id,
    )
    .await
    .map_err(draft_error)?;
    Ok(InlineSuggestionInserted {
        draft_revision: view.revision,
        draft_updated_at: view.updated_at,
        binding: body.binding,
        source: source_ref,
    })
}

struct Marker {
    text: SuggestionText,
    start: i64,
    end: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marker(content: &str) -> Option<(&str, i64, i64)> {
        terminal_marker(content)
    }

    #[test]
    fn terminal_marker_is_the_last_line_after_one_blank_line() {
        let text = "Ответ.\n\n⟦next: Продолжить с тестом.⟧";
        let (phrase, start, end) = marker(text).expect("marker");
        assert_eq!(phrase, "Продолжить с тестом.");
        assert_eq!(&text[start as usize..end as usize], phrase);
        // Перевод строки в конце ответа не мешает.
        assert!(marker(&format!("{text}\n")).is_some());
        // Не-ASCII фраза сохраняется дословно.
        let unicode = "Готово.\n\n⟦next: Проверить 日本語 и 🚀.⟧";
        assert_eq!(marker(unicode).unwrap().0, "Проверить 日本語 и 🚀.");
    }

    #[test]
    fn malformed_markers_and_ambiguous_paragraphs_are_rejected() {
        for text in [
            "Ответ без метки.",
            "⟦next: Начало.⟧",
            "Ответ.\n⟦next: Без пустой строки.⟧",
            "Ответ.\n\n\n⟦next: Лишняя пустая строка.⟧",
            "Ответ.\n\n ⟦next: Отступ.⟧",
            "Ответ.\n\n> ⟦next: Цитата.⟧",
            "Ответ.\n\n⟦next:  Два пробела.⟧",
            "Ответ.\n\n⟦next: Край. ⟧",
            "Ответ.\n\n⟦next: Одна.⟧\n\n⟦next: Вторая.⟧",
            "Ответ.\n\n⟦next: Старая.⟧\nхвост",
            "Ответ.\n\n⟦next: Перевод\nстроки.⟧",
            "Ответ.\n\n⟦next: Таб\tвнутри.⟧",
            "Ответ.\n\n⟦next: Невидимый\u{202e}хвост.⟧",
            "Ответ.\n\n```\n⟦next: В коде.⟧\n```",
            "Ответ.\n\n~~~\nкод\n\n⟦next: В коде без закрытия.⟧",
            "\n\n⟦next: Без ответа.⟧",
            "   \n\n⟦next: Только пробелы.⟧",
            "Ответ.\n\n⟦next: /команда.⟧",
            "Ответ.\n\n⟦next: !команда.⟧",
        ] {
            assert!(marker(text).is_none(), "{text:?}");
        }
    }

    #[test]
    fn closed_code_before_the_marker_is_allowed() {
        let text = "Пример:\n\n```text\nстрока\n```\n\n⟦next: Продолжить.⟧";
        assert_eq!(marker(text).unwrap().0, "Продолжить.");
    }

    #[test]
    fn marker_phrase_limit_is_512_bytes() {
        let text = format!("Ответ.\n\n⟦next: {}⟧", "я".repeat(256));
        assert!(marker(&text).is_some(), "512 bytes fit");
        let text = format!("Ответ.\n\n⟦next: {}⟧", "я".repeat(257));
        assert!(marker(&text).is_none(), "514 bytes are too long");
    }

    #[test]
    fn guidance_example_is_accepted_after_prose_and_a_dil_card() {
        const INLINE_ASSET: &str =
            include_str!("../../canterlot-worker/src/adapter/inline_next_guidance.txt");
        const DIL_ASSET: &str = include_str!("../../canterlot-worker/src/adapter/dil_guidance.txt");
        let examples: Vec<&str> = INLINE_ASSET
            .lines()
            .filter(|line| {
                line.starts_with("⟦next: ")
                    && line.ends_with('⟧')
                    && !line.contains('<')
                    && !line.contains('>')
            })
            .collect();
        assert_eq!(examples.len(), 1, "one concrete example expected");
        let example = examples[0];
        let expected = example
            .strip_prefix("⟦next: ")
            .and_then(|line| line.strip_suffix('⟧'))
            .expect("example marker");
        let open = "[[DIL-SAMPLE:comparison]]\n";
        let close = "\n[[/DIL-SAMPLE]]";
        let rest = DIL_ASSET
            .split_once(open)
            .map(|(_, rest)| rest)
            .expect("comparison sample");
        let card = rest
            .split_once(close)
            .map(|(card, _)| card.trim())
            .expect("sample close");
        assert!(!card.is_empty(), "comparison sample");
        let main = format!("До карточки.\n\n{card}\n\nПосле карточки: вывод в прозе.");
        let text = format!("{main}\n\n{example}");
        let (phrase, start, end) = terminal_marker(&text).expect("accepted example");
        assert!(phrase == expected, "example marker mismatch");
        assert!(start > 0 && end > start, "marker byte bounds");
        assert!(
            text[..text.len() - example.len() - 2] == main,
            "main text preserved"
        );
        assert!(!main.contains("⟦next"));
    }

    #[test]
    fn marker_text_rejects_edges_controls_and_commands() {
        for text in [
            "",
            " Продолжить. ",
            "a\nb",
            "a\tb",
            "a\u{7}b",
            "a\u{202e}b",
            "a⟦b",
            "/help",
            "!ls",
        ] {
            assert!(SuggestionText::from_marker(text).is_err(), "{text:?}");
        }
        assert!(SuggestionText::from_marker("  Продолжить  ").is_err());
        assert!(SuggestionText::from_marker("Продолжить с тестом.").is_ok());
    }
}
