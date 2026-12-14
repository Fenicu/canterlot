//! Строгий выбор источника для будущей родной ветки/копии Pi и OpenCode: только чтение
//! внутри транзакции вызывающего, ничего не пишется и ничего не разрешается.
//!
//! Выбор — не разрешение копировать. База хранит лишь точку `input_fork_cuts` и факты
//! доставки; она не доказывает ни запечатанный воркером префикс, ни живого владельца,
//! ни фактическое переданное представление, ни цепочку нативного дерева. Поэтому
//! успешный выбор всегда возвращает [`GRANT_EVIDENCE_REQUIRED`]: поздняя выдача обязана
//! получить ровно эти доказательства от воркера и заморозить снимок, а отсутствие
//! любого из них — отказ, а не повод довериться базе.
//!
//! Цель только две: ветка строго перед выбранным вводом `N` при доказанном простое, либо
//! read-only боковая копия сквозь последний завершённый ввод `A`, за которым сразу идёт
//! активный обычный ход `B`. Источник — только первичный обычный чат владельца на
//! Pi/OpenCode: не боковая копия, не делегат и не сама ветка. Тексты в выбор не попадают:
//! возвращаются минимальные идентификаторы, попытки и хранимый ключ воркера
//! `c2:<64 строчных hex>` байт в байт как есть. Хаб такой ключ не изобретает и не
//! пересчитывает: устаревший или испорченный формат не проходит проверку. Родная
//! сессия в результат не копируется, а ключ воркера не попадает в `Debug`.

use serde_json::Value;
use sqlx::{PgConnection, Row, types::Json};
use uuid::Uuid;

use crate::model::RunSlot;

/// Доказательства, которых у базы нет и которые обязана предъявить поздняя выдача.
/// Выбор источника их не заменяет и не имитирует.
pub const GRANT_EVIDENCE_REQUIRED: &[&str] = &[
    "worker_sealed_prefix_manifest",
    "online_owner_and_creator_execution_proof",
    "harness_build_and_native_store_identity",
    "transmitted_representation_fingerprint",
    "native_chain_through_boundary_proof",
    "snapshot_fresh_proof_at_freeze",
];

/// Зачем нужен источник.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeSourcePurposeKind {
    /// Родная ветка строго перед выбранным вводом.
    Branch,
    /// Read-only боковая копия сквозь завершённый `A` при активном `B`.
    Side,
}

/// Цель запроса внутри модуля: ветка называет выбранный ввод, боковая копия —
/// фактический активный ввод `B` и его попытку. Функция не ищет «какой-нибудь» ход
/// и никогда не откатывается к более старому `A`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PurposeInternal {
    kind: NativeSourcePurposeKind,
    input_id: Uuid,
    active_dispatch_attempt: i32,
}

/// Активный ход `B` для боковой копии: только идентификаторы и попытка, без текста.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeSourceActiveTurn {
    pub input_id: Uuid,
    pub command_id: Uuid,
    pub dispatch_attempt: i32,
    pub input_seq: i64,
    pub feed_seq: i64,
}

/// Запрос выбора. `owner_id`, ожидаемое текущее исполнение и поколение приходят от
/// доверенного вызывающего; функция всё равно сверяет их с базой и ничему не верит
/// по одному слову.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeSourceRequest {
    pub owner_id: Uuid,
    pub source_conversation_id: Uuid,
    pub expected_execution_id: Uuid,
    pub expected_generation: i64,
    purpose: PurposeInternal,
}

impl NativeSourceRequest {
    /// Ветка перед выбранным вводом.
    pub fn branch(
        owner_id: Uuid,
        source_conversation_id: Uuid,
        expected_execution_id: Uuid,
        expected_generation: i64,
        selected_input_id: Uuid,
    ) -> Self {
        Self {
            owner_id,
            source_conversation_id,
            expected_execution_id,
            expected_generation,
            purpose: PurposeInternal {
                kind: NativeSourcePurposeKind::Branch,
                input_id: selected_input_id,
                active_dispatch_attempt: 0,
            },
        }
    }

    /// Боковая копия при активном ходе `active_input_id` с попыткой `active_dispatch_attempt`.
    pub fn side(
        owner_id: Uuid,
        source_conversation_id: Uuid,
        expected_execution_id: Uuid,
        expected_generation: i64,
        active_input_id: Uuid,
        active_dispatch_attempt: i32,
    ) -> Self {
        Self {
            owner_id,
            source_conversation_id,
            expected_execution_id,
            expected_generation,
            purpose: PurposeInternal {
                kind: NativeSourcePurposeKind::Side,
                input_id: active_input_id,
                active_dispatch_attempt,
            },
        }
    }
}

/// Неизменяемый результат выбора: минимальные идентификаторы границы и ключ воркера.
/// Ни текста, ни префикса, ни родной сессии здесь нет. Ключ воркера — не для логов,
/// `Debug` и интерфейса: его видит только поздняя выдача, которой он нужен как есть.
#[derive(Clone, PartialEq, Eq)]
pub struct NativeSourceSelection {
    pub purpose: NativeSourcePurposeKind,
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub source_conversation_id: Uuid,
    pub harness: String,
    pub expected_execution_id: Uuid,
    pub expected_generation: i64,
    pub accepting_execution_id: Uuid,
    pub accepting_generation: i64,
    /// Граница: выбранный ввод `N` у ветки, завершённый `A` у боковой копии.
    pub boundary_input_id: Uuid,
    pub boundary_command_id: Uuid,
    pub boundary_dispatch_attempt: i32,
    pub boundary_input_seq: i64,
    pub boundary_feed_seq: i64,
    /// Сколько видимых вводов хаба лежит строго до границы ветки либо до `A`
    /// включительно у боковой копии. Это счётчик ленты хаба, а не число родных
    /// записей: равенства с нативным префиксом он не доказывает.
    pub visible_prefix_input_count: i64,
    /// Активный ход `B`; только у боковой копии.
    pub active: Option<NativeSourceActiveTurn>,
    /// Хранимый ключ воркера `c2:<64 строчных hex>` границы, байт в байт. Хаб его не
    /// пересчитывал и ничего под него не подмешивал: цель и активный `B` остаются
    /// отдельными полями. Ключ — не разрешение копировать.
    pub token: String,
    /// Доказательства, оставшиеся за поздней выдачей (см. [`GRANT_EVIDENCE_REQUIRED`]).
    pub grant_evidence_required: &'static [&'static str],
}

impl std::fmt::Debug for NativeSourceSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeSourceSelection")
            .field("purpose", &self.purpose)
            .field("owner_id", &self.owner_id)
            .field("machine_id", &self.machine_id)
            .field("source_conversation_id", &self.source_conversation_id)
            .field("harness", &self.harness)
            .field("expected_execution_id", &self.expected_execution_id)
            .field("expected_generation", &self.expected_generation)
            .field("accepting_execution_id", &self.accepting_execution_id)
            .field("accepting_generation", &self.accepting_generation)
            .field("boundary_input_id", &self.boundary_input_id)
            .field("boundary_command_id", &self.boundary_command_id)
            .field("boundary_dispatch_attempt", &self.boundary_dispatch_attempt)
            .field("boundary_input_seq", &self.boundary_input_seq)
            .field("boundary_feed_seq", &self.boundary_feed_seq)
            .field(
                "visible_prefix_input_count",
                &self.visible_prefix_input_count,
            )
            .field("active", &self.active)
            .field("token", &"<redacted>")
            .field("grant_evidence_required", &self.grant_evidence_required)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum NativeSourceError {
    #[error("invalid native source request")]
    InvalidRequest,
    #[error("source not found for this owner")]
    NotFound,
    #[error("source is not a primary ordinary owner chat on pi or opencode")]
    UnsupportedSource,
    #[error("expected execution is stale")]
    StaleExecution,
    #[error("execution is fenced by a rewind")]
    RewindFenced,
    #[error("a rewind of the source is unresolved")]
    RewindUnresolved,
    #[error("trusted evidence is missing in the database: {0}")]
    MissingEvidence(&'static str),
    #[error("source is not idle")]
    NotIdle,
    #[error("side purpose requires a proven active ordinary turn")]
    SideNotActive,
    #[error("source has uncertain work")]
    UncertainWork,
    #[error("source queue is paused or held")]
    PausedOrHeldWork,
    #[error("source has an open decision")]
    OpenDecision,
    #[error("source has background work")]
    BackgroundWork,
    #[error("source has a compaction")]
    CompactionPresent,
    #[error("selected input not found in the source")]
    InputNotFound,
    #[error("input is rewound")]
    InputRewound,
    #[error("input has no place in the feed")]
    NotDelivered,
    #[error("boundary would be the empty prefix before the first input")]
    EmptyBoundary,
    #[error("input is not an ordinary plain owner turn")]
    UnsupportedInput,
    #[error("turn is ambiguous")]
    AmbiguousTurn,
    #[error("turn is not a settled successful accepted turn")]
    TurnNotSettled,
    #[error("no fork cut is stored for the turn")]
    MissingCut,
    #[error("stored fork cut is conflicted")]
    ConflictedCut,
    #[error("stored fork cut does not match the turn lineage")]
    CutMismatch,
    #[error("no settled predecessor for the active turn")]
    NoSettledPredecessor,
    #[error("turns are not immediately adjacent")]
    GapBetweenTurns,
    #[error("a later turn exists after the bound active turn")]
    LaterTurnExists,
    #[error("active turn does not match the bound input, command or attempt")]
    ActiveTurnMismatch,
    #[error("database error")]
    Db(#[from] sqlx::Error),
}

/// Обычный ход без преобразований: ровно один непустой текстовый блок, а переданное в
/// команде содержание совпадает с хранимым вводом и не несёт вложений, настроек, отката,
/// заметок префикса или чужих указаний. Выражение — только по алиасам `i` и `c`;
/// `coalesce` с `false` не даёт SQL UNKNOWN от пропущенного ключа стать «не плохим».
const PLAIN_TURN: &str = "coalesce(( \
    coalesce(jsonb_typeof(c.payload),'')='object' \
    and jsonb_typeof(i.content)='array' \
    and (case when jsonb_typeof(i.content)='array' \
              then jsonb_array_length(i.content) else -1 end)=1 \
    and jsonb_typeof(i.content->0)='object' \
    and jsonb_typeof(i.content->0->'type')='string' \
    and i.content->0->>'type'='text' \
    and jsonb_typeof(i.content->0->'text')='string' \
    and btrim(i.content->0->>'text')<>'' \
    and jsonb_typeof(c.payload->'content')='array' \
    and c.payload->'content'=i.content \
    and jsonb_typeof(c.payload->'input_id')='string' \
    and c.payload->>'input_id'=i.id::text \
    and jsonb_typeof(c.payload->'conversation_id')='string' \
    and c.payload->>'conversation_id'=i.conversation_id::text \
    and (case when not (c.payload ? 'attachment_ids') then true \
              when jsonb_typeof(c.payload->'attachment_ids')='array' \
              then jsonb_array_length(c.payload->'attachment_ids')=0 \
              else false end) \
    and (case when not (c.payload ? 'merge_branches') then true \
              when jsonb_typeof(c.payload->'merge_branches')='array' \
              then jsonb_array_length(c.payload->'merge_branches')=0 \
              else false end) \
    and (not (c.payload ? 'settings') or c.payload->'settings'='{}'::jsonb) \
    and not (c.payload ? 'rewind_id') and not (c.payload ? 'rewind_preface') \
    and not (c.payload ? 'rewind_excerpt') and not (c.payload ? 'side_preface') \
    and not (c.payload ? 'fork_recipe') \
    and not (c.payload ? 'expected_running_command_id') \
    and not (c.payload ? 'expected_turn_id') \
), false)";

const VISIBLE_INPUT: &str = "i.conversation_id=$1 and i.feed_seq is not null \
    and i.state not in ('cancelled','rejected') \
    and canterlot_rewound_input(i.conversation_id,i.feed_seq) is null";

struct BoundaryTurn {
    input_id: Uuid,
    command_id: Uuid,
    dispatch_attempt: i32,
    input_seq: i64,
    feed_seq: i64,
    accepting_execution_id: Uuid,
    accepting_generation: i64,
    native_session_id: String,
    cut: String,
}

/// Проверка завершённого граничного хода (`N` у ветки, `A` у боковой копии) вместе с
/// сохранённой точкой. Возвращает ход и значения точки только для токена: наружу они
/// не уходят.
async fn settled_boundary(
    conn: &mut PgConnection,
    request: &NativeSourceRequest,
    machine_id: Uuid,
    harness: &str,
    input_id: Uuid,
) -> Result<BoundaryTurn, NativeSourceError> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "select i.id input_id,i.command_id,i.state,i.origin is not null has_origin,
                i.service_note,i.owner_authored,i.direct_owner_input,
                i.retry_of is not null has_retry,
                i.input_seq,i.feed_seq,
                c.kind,c.machine_id,c.conversation_id cmd_conversation,
                c.execution_id,c.execution_generation,c.dispatch_attempt,
                c.delivery_state,c.last_status,coalesce(c.result->>'superseded','') superseded,
                e.conversation_id exec_conversation,e.generation,e.native_conversation_id,e.state exec_state,
                e.retired_reason is not null retired,
                canterlot_rewound_input(i.conversation_id,i.feed_seq) is not null rewound,
                ({PLAIN_TURN}) plain,
                exists(select 1 from commands s where s.kind='steer_input' \
                        and s.target_command_id=c.id) steered,
                f.cut,f.harness cut_harness,f.native_session_id cut_native,
                f.command_id cut_command,f.execution_id cut_execution,
                coalesce(f.conflicted,false) cut_conflicted, f.input_id is not null has_cut,
                r.finished_at is not null run_finished,r.outcome run_outcome,
                coalesce(r.forced_close,false) run_forced,
                r.execution_id run_execution,r.conversation_id run_conversation
           from inputs i
           join commands c on c.id=i.command_id
           join executions e on e.id=c.execution_id
           left join input_fork_cuts f on f.input_id=i.id
           left join runs r on r.input_command_id=c.id
          where i.id=$1 and i.conversation_id=$2 and i.owner_id=$3"
    )))
    .bind(input_id)
    .bind(request.source_conversation_id)
    .bind(request.owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Err(NativeSourceError::InputNotFound);
    };
    if row.try_get::<bool, _>("rewound")? {
        return Err(NativeSourceError::InputRewound);
    }
    let feed_seq: Option<i64> = row.try_get("feed_seq")?;
    let Some(feed_seq) = feed_seq else {
        return Err(NativeSourceError::NotDelivered);
    };
    if row.try_get::<String, _>("state")? != "accepted"
        || row.try_get::<String, _>("delivery_state")? != "completed"
        || row.try_get::<Option<String>, _>("last_status")? != Some("accepted".to_owned())
        || !row.try_get::<String, _>("superseded")?.is_empty()
    {
        return Err(NativeSourceError::TurnNotSettled);
    }
    if row.try_get::<bool, _>("has_origin")?
        || row.try_get::<bool, _>("service_note")?
        || !row.try_get::<bool, _>("owner_authored")?
        || !row.try_get::<bool, _>("direct_owner_input")?
        || row.try_get::<bool, _>("has_retry")?
    {
        return Err(NativeSourceError::UnsupportedInput);
    }
    let plain: bool = row.try_get("plain")?;
    let command_id: Uuid = row.try_get("command_id")?;
    let accepting_execution_id: Uuid = row.try_get("execution_id")?;
    let accepting_generation: i64 = row.try_get("generation")?;
    if row.try_get::<String, _>("kind")? != "deliver_input"
        || row.try_get::<Uuid, _>("machine_id")? != machine_id
        || row.try_get::<Option<Uuid>, _>("cmd_conversation")?
            != Some(request.source_conversation_id)
        || row.try_get::<Uuid, _>("exec_conversation")? != request.source_conversation_id
        || row.try_get::<Option<i64>, _>("execution_generation")? != Some(accepting_generation)
    {
        return Err(NativeSourceError::AmbiguousTurn);
    }
    if !plain {
        return Err(NativeSourceError::UnsupportedInput);
    }
    if row.try_get::<bool, _>("steered")? {
        return Err(NativeSourceError::AmbiguousTurn);
    }
    let boundary_attempt: i32 = row.try_get("dispatch_attempt")?;
    if boundary_attempt <= 0 {
        return Err(NativeSourceError::AmbiguousTurn);
    }
    if matches!(
        row.try_get::<String, _>("exec_state")?.as_str(),
        "failed" | "owner_lost"
    ) {
        return Err(NativeSourceError::StaleExecution);
    }
    if row.try_get::<bool, _>("retired")? {
        return Err(NativeSourceError::RewindFenced);
    }
    if crate::rewinds::fenced(&mut *conn, accepting_execution_id).await? {
        return Err(NativeSourceError::RewindFenced);
    }
    let run_finished: bool = row.try_get("run_finished")?;
    if !run_finished
        || row.try_get::<Option<String>, _>("run_outcome")? != Some("completed".to_owned())
        || row.try_get::<bool, _>("run_forced")?
    {
        return Err(NativeSourceError::TurnNotSettled);
    }
    if row.try_get::<Option<Uuid>, _>("run_execution")? != Some(accepting_execution_id)
        || row.try_get::<Option<Uuid>, _>("run_conversation")?
            != Some(request.source_conversation_id)
    {
        return Err(NativeSourceError::AmbiguousTurn);
    }
    if !row.try_get::<bool, _>("has_cut")? {
        return Err(NativeSourceError::MissingCut);
    }
    if row.try_get::<bool, _>("cut_conflicted")? {
        return Err(NativeSourceError::ConflictedCut);
    }
    let native_session_id: Option<String> = row.try_get("native_conversation_id")?;
    let cut_native: String = row.try_get("cut_native")?;
    let cut: String = row.try_get("cut")?;
    let valid_native =
        |value: &str| !value.is_empty() && value.len() <= 1024 && !value.contains('\0');
    if row.try_get::<String, _>("cut_harness")? != harness
        || row.try_get::<Uuid, _>("cut_command")? != command_id
        || row.try_get::<Uuid, _>("cut_execution")? != accepting_execution_id
        || native_session_id.as_deref() != Some(cut_native.as_str())
        || !valid_native(&cut_native)
        || !valid_worker_key(&cut)
    {
        return Err(NativeSourceError::CutMismatch);
    }
    Ok(BoundaryTurn {
        input_id,
        command_id,
        dispatch_attempt: row.try_get("dispatch_attempt")?,
        input_seq: row.try_get("input_seq")?,
        feed_seq,
        accepting_execution_id,
        accepting_generation,
        native_session_id: cut_native,
        cut,
    })
}

/// Все видимые вводы из диапазона префикса обязаны быть завершёнными обычными ходами
/// владельца без преобразований, с одной принятой командой, одним успешным ходом и
/// сохранённой точкой той же родной сессии: влитый, служебный, вложенный, неоднозначный
/// или недоказанный ввод делает префикс недоказанным целиком — заменять его нельзя.
/// Левые соединения не дают пропущенной строке исчезнуть из счёта; это проверка
/// пригодности записей хаба, а не доказательство непрерывности нативного дерева.
async fn prefix_inputs(
    conn: &mut PgConnection,
    request: &NativeSourceRequest,
    machine_id: Uuid,
    harness: &str,
    native_session_id: &str,
    before_feed_seq: Option<i64>,
    through_feed_seq: Option<i64>,
) -> Result<i64, NativeSourceError> {
    let sql = format!(
        "select count(*)::bigint total,
                count(*) filter(where not coalesce((
                    c.id is not null
                    and i.owner_id=$5
                    and i.origin is null
                    and not i.service_note
                    and i.owner_authored
                    and i.direct_owner_input
                    and i.retry_of is null
                    and i.state='accepted'
                    and c.kind='deliver_input'
                    and c.machine_id=$2
                    and c.conversation_id is not null and c.conversation_id=$1
                    and c.execution_id is not null
                    and c.execution_generation is not null
                    and c.dispatch_attempt>0
                    and c.delivery_state='completed'
                    and c.last_status='accepted'
                    and coalesce(c.result->>'superseded','')=''
                    and exists(select 1 from executions e where e.id=c.execution_id
                               and e.conversation_id=$1 and e.generation=c.execution_generation
                               and e.retired_reason is null)
                    and not exists(select 1 from commands s where s.kind='steer_input'
                               and s.target_command_id=c.id)
                    and ({PLAIN_TURN})
                ), false))::bigint bad_shape,
                count(*) filter(where not coalesce((
                    r.input_command_id is not null
                    and r.finished_at is not null
                    and r.outcome='completed'
                    and not r.forced_close
                ), false))::bigint bad_run_settle,
                count(*) filter(where c.id is not null and r.input_command_id is not null and (
                    r.execution_id is distinct from c.execution_id
                    or r.conversation_id is distinct from c.conversation_id
                ))::bigint bad_run_match,
                count(*) filter(where f.input_id is null)::bigint missing_cut,
                count(*) filter(where f.input_id is not null and f.conflicted)::bigint bad_cut_conflict,
                count(*) filter(where f.input_id is not null and not f.conflicted and not coalesce((
                    c.id is not null
                    and f.command_id=c.id
                    and f.execution_id=c.execution_id
                    and f.harness=$6
                    and f.native_session_id=$7
                    and f.cut ~ '^c2:[0-9a-f]{{64}}$'
                    and f.cut <> ('c2:' || repeat('0',64))
                ), false))::bigint bad_cut_mismatch
           from inputs i
           left join commands c on c.id=i.command_id
           left join runs r on r.input_command_id=c.id
           left join input_fork_cuts f on f.input_id=i.id
          where {VISIBLE_INPUT}
            and ($3::bigint is null or i.feed_seq<$3)
            and ($4::bigint is null or i.feed_seq<=$4)"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(request.source_conversation_id)
        .bind(machine_id)
        .bind(before_feed_seq)
        .bind(through_feed_seq)
        .bind(request.owner_id)
        .bind(harness)
        .bind(native_session_id)
        .fetch_one(&mut *conn)
        .await?;
    if row.try_get::<i64, _>("bad_shape")? > 0 {
        return Err(NativeSourceError::UnsupportedInput);
    }
    if row.try_get::<i64, _>("bad_run_settle")? > 0 {
        return Err(NativeSourceError::TurnNotSettled);
    }
    if row.try_get::<i64, _>("bad_run_match")? > 0 {
        return Err(NativeSourceError::AmbiguousTurn);
    }
    if row.try_get::<i64, _>("missing_cut")? > 0 {
        return Err(NativeSourceError::MissingCut);
    }
    if row.try_get::<i64, _>("bad_cut_conflict")? > 0 {
        return Err(NativeSourceError::ConflictedCut);
    }
    if row.try_get::<i64, _>("bad_cut_mismatch")? > 0 {
        return Err(NativeSourceError::CutMismatch);
    }
    Ok(row.try_get("total")?)
}

/// Ключ воркера: ровно `c2:` и 64 строчных hex, не нулевой. Всё остальное — устаревший
/// или испорченный формат точки, и хаб никогда не пересчитывает его в «похожий» ключ.
fn valid_worker_key(value: &str) -> bool {
    let Some(hex) = value.strip_prefix("c2:") else {
        return false;
    };
    hex.len() == 64
        && hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && hex.bytes().any(|byte| byte != b'0')
}

type QueueRow = (String, Option<Uuid>, Option<i32>, Json<Value>, Json<Value>);

/// Строгий read-only выбор источника внутри транзакции вызывающего. Ничего не пишет,
/// ничего не раздаёт и не меняет унаследованный путь веток/копий. Успех означает лишь,
/// что записи базы согласованно называют границу при точном ожидаемом исполнении;
/// копию по этому выбору всё ещё должен доказать и заморозить поздний воркерный путь.
pub async fn select_native_source_in_tx(
    conn: &mut PgConnection,
    request: &NativeSourceRequest,
) -> Result<NativeSourceSelection, NativeSourceError> {
    if request.owner_id == Uuid::nil()
        || request.source_conversation_id == Uuid::nil()
        || request.expected_execution_id == Uuid::nil()
        || request.expected_generation <= 0
        || request.purpose.input_id == Uuid::nil()
        || (request.purpose.kind == NativeSourcePurposeKind::Side
            && request.purpose.active_dispatch_attempt <= 0)
    {
        return Err(NativeSourceError::InvalidRequest);
    }
    // Очередь берётся первой, как в общем порядке блокировок хаба: её строка держит
    // выдачу и паузы. Отсутствие очереди при живом разговоре — отсутствие доказательства.
    let queue: Option<QueueRow> = sqlx::query_as(
        "select run_slot,run_slot_input_id,run_slot_attempt,pause_reasons,hold_reasons
               from queue_state where conversation_id=$1 for share",
    )
    .bind(request.source_conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let source = sqlx::query(
        "select c.machine_id,c.harness,c.side_of,c.parent_conversation_id,c.spawn_depth,
                m.owner_id machine_owner,
                exists(select 1 from conversation_branches b
                         where b.conversation_id=c.id) is_branch_child
           from conversations c join machines m on m.id=c.machine_id
          where c.id=$1 and c.owner_id=$2 and c.trashed_at is null for share of c",
    )
    .bind(request.source_conversation_id)
    .bind(request.owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(source) = source else {
        return Err(NativeSourceError::NotFound);
    };
    let Some((run_slot, run_slot_input_id, run_slot_attempt, pause_reasons, hold_reasons)) = queue
    else {
        return Err(NativeSourceError::MissingEvidence("queue_state"));
    };
    let machine_id: Uuid = source.try_get("machine_id")?;
    let harness: String = source.try_get("harness")?;
    if !matches!(harness.as_str(), "pi" | "opencode")
        || source.try_get::<Uuid, _>("machine_owner")? != request.owner_id
        || source.try_get::<Option<Uuid>, _>("side_of")?.is_some()
        || source
            .try_get::<Option<Uuid>, _>("parent_conversation_id")?
            .is_some()
        || source.try_get::<i32, _>("spawn_depth")? > 0
        || source.try_get::<bool, _>("is_branch_child")?
    {
        return Err(NativeSourceError::UnsupportedSource);
    }
    let expected = sqlx::query(
        "select state,generation,native_conversation_id,retired_reason is not null retired
           from executions where id=$1 and conversation_id=$2 for share",
    )
    .bind(request.expected_execution_id)
    .bind(request.source_conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(expected) = expected else {
        return Err(NativeSourceError::StaleExecution);
    };
    if expected.try_get::<i64, _>("generation")? != request.expected_generation
        || expected.try_get::<bool, _>("retired")?
    {
        return Err(NativeSourceError::StaleExecution);
    }
    let expected_state_early: String = expected.try_get("state")?;
    if matches!(expected_state_early.as_str(), "failed" | "owner_lost") {
        return Err(NativeSourceError::StaleExecution);
    }
    // Ожидаемое исполнение обязано быть самым свежим у обеих целей уже здесь:
    // боковая копия не должна смотреть на живой, но давно заменённый процесс.
    let newer_early: bool = sqlx::query_scalar(
        "select exists(select 1 from executions where conversation_id=$1 \
                                  and generation>$2)",
    )
    .bind(request.source_conversation_id)
    .bind(request.expected_generation)
    .fetch_one(&mut *conn)
    .await?;
    if newer_early {
        return Err(NativeSourceError::StaleExecution);
    }
    if crate::rewinds::fenced(&mut *conn, request.expected_execution_id).await? {
        return Err(NativeSourceError::RewindFenced);
    }
    if crate::rewinds::unresolved(&mut *conn, request.source_conversation_id).await? {
        return Err(NativeSourceError::RewindUnresolved);
    }
    let derived: Option<(String, Json<Value>)> = sqlx::query_as(
        "select activity_state,activity_evidence from conversation_derived
          where conversation_id=$1 for share",
    )
    .bind(request.source_conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((activity_state, evidence)) = derived.map(|(state, evidence)| (state, evidence.0))
    else {
        return Err(NativeSourceError::MissingEvidence("activity_state"));
    };
    // Свидетельство обязано быть объектом ровно того состояния, что в строке:
    // неизвестный или противоречащий вид не доказывает ни простоя, ни работы.
    if !evidence.is_object()
        || evidence.get("kind").and_then(Value::as_str) != Some(activity_state.as_str())
    {
        return Err(NativeSourceError::MissingEvidence("activity_evidence"));
    }
    match evidence.get("background_work") {
        None | Some(Value::Null) => {}
        Some(Value::Number(number)) => match number.as_i64() {
            Some(0) => {}
            Some(count) if count > 0 => return Err(NativeSourceError::BackgroundWork),
            _ => return Err(NativeSourceError::MissingEvidence("activity_evidence")),
        },
        _ => return Err(NativeSourceError::MissingEvidence("activity_evidence")),
    }
    let background_running: bool = sqlx::query_scalar(
        "select exists(select 1 from background_tasks
                         where conversation_id=$1 and state='running')",
    )
    .bind(request.source_conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    if background_running {
        return Err(NativeSourceError::BackgroundWork);
    }
    // Паузы запрещены всегда. Удержания — только те, что ровно соответствуют цели:
    // простое без живого хода либо идущий ход; прочие означают работу неопределённой судьбы.
    let paused = pause_reasons
        .0
        .as_array()
        .is_some_and(|items| !items.is_empty());
    let held_reasons: Vec<String> = hold_reasons
        .0
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("reason").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let allowed_holds: &[&str] = match request.purpose.kind {
        NativeSourcePurposeKind::Branch => &["no_live_execution"],
        NativeSourcePurposeKind::Side => &["run_in_progress"],
    };
    // Само по себе расхождение удержаний с целью ещё не решает: сначала цель должна
    // доказать свой режим (простой у ветки, активный ход у копии), и лишь потом
    // очередь обязана выглядеть ровно как этот режим.
    let queue_bad = paused
        || hold_reasons.0.as_array().is_none()
        || held_reasons.len() != hold_reasons.0.as_array().map_or(0, Vec::len)
        || held_reasons
            .iter()
            .any(|reason| !allowed_holds.contains(&reason.as_str()));
    let open_decision: bool = sqlx::query_scalar(
        "select exists(select 1 from requests where conversation_id=$1 \
                          and state in ('open','decision_saved','decision_transmitting',\
                                        'decision_unconfirmed')) \
         or exists(select 1 from secret_requests where conversation_id=$1 \
                          and state in ('open','sending','delivered','lost'))",
    )
    .bind(request.source_conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    if open_decision {
        return Err(NativeSourceError::OpenDecision);
    }
    let compacted: bool =
        sqlx::query_scalar("select exists(select 1 from compactions where conversation_id=$1)")
            .bind(request.source_conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    if compacted {
        return Err(NativeSourceError::CompactionPresent);
    }

    let expected_state: String = expected.try_get("state")?;
    let expected_native: Option<String> = expected.try_get("native_conversation_id")?;

    match request.purpose.kind {
        NativeSourcePurposeKind::Branch => {
            let slot = RunSlot::from_columns(&run_slot, run_slot_input_id, run_slot_attempt);
            if activity_state != "idle" || !matches!(slot, Ok(RunSlot::Free)) {
                return Err(NativeSourceError::NotIdle);
            }
            if matches!(expected_state.as_str(), "starting" | "stopping") {
                return Err(NativeSourceError::NotIdle);
            }
            if queue_bad {
                return Err(NativeSourceError::PausedOrHeldWork);
            }
            let uncertain: bool = sqlx::query_scalar(
                "select exists(select 1 from runs where conversation_id=$1 \
                                  and finished_at is null) \
                 or exists(select 1 from inputs where conversation_id=$1 \
                                  and state not in ('accepted','cancelled','rejected'))",
            )
            .bind(request.source_conversation_id)
            .fetch_one(&mut *conn)
            .await?;
            if uncertain {
                return Err(NativeSourceError::UncertainWork);
            }
            let boundary = settled_boundary(
                conn,
                request,
                machine_id,
                &harness,
                request.purpose.input_id,
            )
            .await?;
            if boundary.accepting_execution_id != request.expected_execution_id {
                // Другой, более поздний процесс той же родной сессии допустим только
                // при доказанном совпадении родной идентичности обеих строк.
                if boundary.accepting_generation >= request.expected_generation
                    || expected_native.as_deref() != Some(boundary.native_session_id.as_str())
                {
                    return Err(NativeSourceError::CutMismatch);
                }
            }
            let prefix = prefix_inputs(
                conn,
                request,
                machine_id,
                &harness,
                &boundary.native_session_id,
                Some(boundary.feed_seq),
                None,
            )
            .await?;
            if prefix == 0 {
                return Err(NativeSourceError::EmptyBoundary);
            }
            let token = boundary.cut.clone();
            Ok(NativeSourceSelection {
                purpose: NativeSourcePurposeKind::Branch,
                owner_id: request.owner_id,
                machine_id,
                source_conversation_id: request.source_conversation_id,
                harness,
                expected_execution_id: request.expected_execution_id,
                expected_generation: request.expected_generation,
                accepting_execution_id: boundary.accepting_execution_id,
                accepting_generation: boundary.accepting_generation,
                boundary_input_id: boundary.input_id,
                boundary_command_id: boundary.command_id,
                boundary_dispatch_attempt: boundary.dispatch_attempt,
                boundary_input_seq: boundary.input_seq,
                boundary_feed_seq: boundary.feed_seq,
                visible_prefix_input_count: prefix,
                active: None,
                token,
                grant_evidence_required: GRANT_EVIDENCE_REQUIRED,
            })
        }
        NativeSourcePurposeKind::Side => {
            let slot = RunSlot::from_columns(&run_slot, run_slot_input_id, run_slot_attempt)
                .map_err(|_| NativeSourceError::ActiveTurnMismatch)?;
            if activity_state != "working"
                || expected_state != "running"
                || !matches!(&slot, RunSlot::Running { .. })
            {
                return Err(NativeSourceError::SideNotActive);
            }
            if queue_bad {
                return Err(NativeSourceError::PausedOrHeldWork);
            }
            let active_input_id = request.purpose.input_id;
            let active_attempt = request.purpose.active_dispatch_attempt;
            let RunSlot::Running {
                input_id: slotted_input_id,
            } = slot
            else {
                return Err(NativeSourceError::SideNotActive);
            };
            if slotted_input_id != active_input_id {
                return Err(NativeSourceError::ActiveTurnMismatch);
            }
            // Активный `B`: принятый обычным путём именно ожидаемым исполнением и
            // попыткой, без точки (её у активного хода ещё нет) и без влитого соседа.
            // Замок на самом вводе и его принятой команде удерживает попытку и
            // идентичность до конца транзакции; строка хода присоединена слева и не
            // блокируется, потому что может отсутствовать.
            let active_row = sqlx::query(sqlx::AssertSqlSafe(format!(
                "select i.command_id,i.state,i.origin is not null has_origin,
                        i.service_note,i.owner_authored,i.direct_owner_input,
                        i.retry_of is not null has_retry,
                        i.owner_id active_owner,i.conversation_id active_conversation,
                        i.input_seq,i.feed_seq,c.kind,c.machine_id,c.conversation_id cmd_conversation,
                        c.execution_id,c.execution_generation,c.dispatch_attempt,
                        c.delivery_state,c.last_status,coalesce(c.result->>'superseded','') superseded,
                        canterlot_rewound_input(i.conversation_id,i.feed_seq) is not null rewound,
                        ({PLAIN_TURN}) plain,
                        exists(select 1 from commands s where s.kind='steer_input' \
                                and s.target_command_id=c.id) steered,
                        r.input_command_id is not null has_run,
                        r.finished_at is not null run_finished,r.outcome run_outcome,
                        coalesce(r.forced_close,false) run_forced,
                        r.execution_id run_execution,r.conversation_id run_conversation
                   from inputs i
                   join commands c on c.id=i.command_id
                   left join runs r on r.input_command_id=c.id
                  where i.id=$1 and i.conversation_id=$2 and i.owner_id=$3
                  for share of i, c"
            )))
            .bind(active_input_id)
            .bind(request.source_conversation_id)
            .bind(request.owner_id)
            .fetch_optional(&mut *conn)
            .await?;
            let Some(active_row) = active_row else {
                return Err(NativeSourceError::ActiveTurnMismatch);
            };
            if active_row.try_get::<bool, _>("rewound")? {
                return Err(NativeSourceError::InputRewound);
            }
            let active_feed_seq: Option<i64> = active_row.try_get("feed_seq")?;
            let Some(active_feed_seq) = active_feed_seq else {
                return Err(NativeSourceError::ActiveTurnMismatch);
            };
            let active_command_id: Uuid = active_row.try_get("command_id")?;
            let active_input_seq: i64 = active_row.try_get("input_seq")?;
            let recorded_attempt: i32 = active_row.try_get("dispatch_attempt")?;
            if recorded_attempt <= 0
                || recorded_attempt != active_attempt
                || active_row.try_get::<Uuid, _>("active_owner")? != request.owner_id
                || active_row.try_get::<Uuid, _>("active_conversation")?
                    != request.source_conversation_id
                || active_row.try_get::<String, _>("state")? != "accepted"
                || active_row.try_get::<String, _>("kind")? != "deliver_input"
                || active_row.try_get::<Uuid, _>("machine_id")? != machine_id
                || active_row.try_get::<Option<Uuid>, _>("cmd_conversation")?
                    != Some(request.source_conversation_id)
                || active_row.try_get::<Uuid, _>("execution_id")? != request.expected_execution_id
                || active_row.try_get::<Option<i64>, _>("execution_generation")?
                    != Some(request.expected_generation)
                || active_row.try_get::<String, _>("delivery_state")? != "completed"
                || active_row.try_get::<Option<String>, _>("last_status")?
                    != Some("accepted".to_owned())
                || !active_row.try_get::<String, _>("superseded")?.is_empty()
            {
                return Err(NativeSourceError::ActiveTurnMismatch);
            }
            if active_row.try_get::<bool, _>("has_origin")?
                || active_row.try_get::<bool, _>("service_note")?
                || !active_row.try_get::<bool, _>("owner_authored")?
                || !active_row.try_get::<bool, _>("direct_owner_input")?
                || active_row.try_get::<bool, _>("has_retry")?
                || !active_row.try_get::<bool, _>("plain")?
            {
                return Err(NativeSourceError::UnsupportedInput);
            }
            if active_row.try_get::<bool, _>("steered")? {
                return Err(NativeSourceError::AmbiguousTurn);
            }
            if !active_row.try_get::<bool, _>("has_run")?
                || active_row.try_get::<bool, _>("run_finished")?
                || active_row
                    .try_get::<Option<String>, _>("run_outcome")?
                    .is_some()
                || active_row.try_get::<bool, _>("run_forced")?
                || active_row.try_get::<Option<Uuid>, _>("run_execution")?
                    != Some(request.expected_execution_id)
                || active_row.try_get::<Option<Uuid>, _>("run_conversation")?
                    != Some(request.source_conversation_id)
            {
                return Err(NativeSourceError::ActiveTurnMismatch);
            }
            // У активного `B` точки быть не может: его ход ещё не завершён, и запись
            // точки означала бы, что границу уже кто-то объявил завершённой.
            let active_has_cut: bool = sqlx::query_scalar(
                "select exists(select 1 from input_fork_cuts where input_id=$1)",
            )
            .bind(active_input_id)
            .fetch_one(&mut *conn)
            .await?;
            if active_has_cut {
                return Err(NativeSourceError::ActiveTurnMismatch);
            }
            // Более поздний ввод после `B` и любой второй незавершённый ход делают
            // границу недоказанной: сюда же попадают поставленные и влитые соседи.
            let later: bool = sqlx::query_scalar(
                "select exists(select 1 from inputs where conversation_id=$1 \
                                  and state not in ('cancelled','rejected') and input_seq>$2) \
                 or exists(select 1 from runs r where r.conversation_id=$1 \
                                  and r.finished_at is null \
                                  and r.input_command_id is distinct from $3) \
                 or exists(select 1 from inputs where conversation_id=$1 \
                                  and state not in ('accepted','cancelled','rejected') \
                                  and id is distinct from $4)",
            )
            .bind(request.source_conversation_id)
            .bind(active_input_seq)
            .bind(active_command_id)
            .bind(active_input_id)
            .fetch_one(&mut *conn)
            .await?;
            if later {
                return Err(NativeSourceError::LaterTurnExists);
            }
            let predecessor: Option<(Uuid, i64, i64)> = sqlx::query_as(
                "select i.id,i.input_seq,i.feed_seq from inputs i
                  where i.conversation_id=$1 and i.feed_seq is not null and i.feed_seq<$2
                    and i.state not in ('cancelled','rejected')
                    and canterlot_rewound_input(i.conversation_id,i.feed_seq) is null
                  order by i.feed_seq desc limit 1",
            )
            .bind(request.source_conversation_id)
            .bind(active_feed_seq)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((predecessor_id, _predecessor_seq, _predecessor_feed)) = predecessor else {
                return Err(NativeSourceError::NoSettledPredecessor);
            };
            let boundary =
                settled_boundary(conn, request, machine_id, &harness, predecessor_id).await?;
            if boundary.accepting_execution_id != request.expected_execution_id
                || boundary.accepting_generation != request.expected_generation
            {
                return Err(NativeSourceError::CutMismatch);
            }
            // Порядок ленты и порядок выдачи обязаны совпадать: расхождение между
            // `feed_seq` и `input_seq` у пары `A`/`B` — противоречивая история.
            if boundary.input_seq >= active_input_seq || boundary.feed_seq >= active_feed_seq {
                return Err(NativeSourceError::GapBetweenTurns);
            }
            let predecessor_by_seq: Option<Uuid> = sqlx::query_scalar(
                "select i.id from inputs i
                  where i.conversation_id=$1 and i.feed_seq is not null and i.input_seq<$2
                    and i.state not in ('cancelled','rejected')
                    and canterlot_rewound_input(i.conversation_id,i.feed_seq) is null
                  order by i.input_seq desc limit 1",
            )
            .bind(request.source_conversation_id)
            .bind(active_input_seq)
            .fetch_optional(&mut *conn)
            .await?;
            if predecessor_by_seq != Some(predecessor_id) {
                return Err(NativeSourceError::GapBetweenTurns);
            }
            // Между `A` и `B` не должно быть ничего, включая ввод ещё без места в ленте.
            let gap_after: bool = sqlx::query_scalar(
                "select exists(select 1 from inputs where conversation_id=$1 \
                                  and state not in ('cancelled','rejected') \
                                  and input_seq>$2 and input_seq<$3)",
            )
            .bind(request.source_conversation_id)
            .bind(boundary.input_seq)
            .bind(active_input_seq)
            .fetch_one(&mut *conn)
            .await?;
            if gap_after {
                return Err(NativeSourceError::GapBetweenTurns);
            }
            let prefix = prefix_inputs(
                conn,
                request,
                machine_id,
                &harness,
                &boundary.native_session_id,
                None,
                Some(boundary.feed_seq),
            )
            .await?;
            let active = NativeSourceActiveTurn {
                input_id: active_input_id,
                command_id: active_command_id,
                dispatch_attempt: recorded_attempt,
                input_seq: active_input_seq,
                feed_seq: active_feed_seq,
            };
            let token = boundary.cut.clone();
            Ok(NativeSourceSelection {
                purpose: NativeSourcePurposeKind::Side,
                owner_id: request.owner_id,
                machine_id,
                source_conversation_id: request.source_conversation_id,
                harness,
                expected_execution_id: request.expected_execution_id,
                expected_generation: request.expected_generation,
                accepting_execution_id: boundary.accepting_execution_id,
                accepting_generation: boundary.accepting_generation,
                boundary_input_id: boundary.input_id,
                boundary_command_id: boundary.command_id,
                boundary_dispatch_attempt: boundary.dispatch_attempt,
                boundary_input_seq: boundary.input_seq,
                boundary_feed_seq: boundary.feed_seq,
                visible_prefix_input_count: prefix,
                active: Some(active),
                token,
                grant_evidence_required: GRANT_EVIDENCE_REQUIRED,
            })
        }
    }
}

#[cfg(test)]
pub(crate) mod test_flow {
    use super::*;
    use canterlot_proto::worker::v1::{ForkCut, ResolvedForkCut, RunEnd, RunFinished};
    use sqlx::PgPool;

    pub(crate) struct Flow {
        pub seed: crate::testkit::Seed,
        pub execution: crate::executions::StartedExecution,
        pub reference: crate::blocks::ExecutionRef,
        pub native_session_id: String,
        pub base_time: chrono::DateTime<chrono::Utc>,
    }

    pub(crate) struct ActiveTurn {
        pub input_id: Uuid,
        pub command_id: Uuid,
        pub attempt: i32,
        pub started_at: chrono::DateTime<chrono::Utc>,
    }

    fn gate() -> crate::delivery::dispatch::GateInputs {
        crate::delivery::dispatch::GateInputs {
            machine_available: true,
            machine_reconciled: true,
            session_capabilities: vec!["pilot_v1".to_owned()],
        }
    }

    pub(crate) async fn refresh_activity(pool: &PgPool, conversation_id: Uuid) {
        let thresholds =
            crate::activity::Thresholds::from(&crate::config::ActivityConfig::default());
        crate::activity::refresh_live(
            pool,
            conversation_id,
            &thresholds,
            std::time::Duration::from_secs(60),
            false,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }

    pub(crate) async fn start_opencode_execution(pool: &PgPool, native: &str) -> Flow {
        let seed = crate::testkit::seed(pool).await;
        sqlx::query("update conversations set harness='opencode' where id=$1")
            .bind(seed.conversation_id)
            .execute(pool)
            .await
            .unwrap();
        let started =
            crate::executions::start(pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
                .await
                .unwrap();
        for state in [
            crate::model::ExecutionState::Starting,
            crate::model::ExecutionState::Running,
        ] {
            crate::executions::set_state(pool, started.execution_id, state, None, Uuid::now_v7())
                .await
                .unwrap();
        }
        sqlx::query("update executions set native_conversation_id=$2 where id=$1")
            .bind(started.execution_id)
            .bind(native)
            .execute(pool)
            .await
            .unwrap();
        let reference = crate::blocks::ExecutionRef {
            execution_id: started.execution_id,
            conversation_id: seed.conversation_id,
            machine_id: seed.machine_id,
        };
        let base_time: chrono::DateTime<chrono::Utc> =
            sqlx::query_scalar("select created_at from conversations where id=$1")
                .bind(seed.conversation_id)
                .fetch_one(pool)
                .await
                .unwrap();
        Flow {
            seed,
            execution: started,
            reference,
            native_session_id: native.to_owned(),
            base_time,
        }
    }

    async fn submit_with(
        pool: &PgPool,
        flow: &Flow,
        text: &str,
        delayed: bool,
    ) -> crate::delivery::SubmittedInput {
        let mut tx = crate::db::begin(pool).await.unwrap();
        let req = crate::delivery::SubmitInput {
            owner_id: flow.seed.owner_id,
            conversation_id: flow.seed.conversation_id,
            idempotency_key: Uuid::now_v7().to_string(),
            content: vec![crate::delivery::ContentBlock::Text {
                text: text.to_owned(),
            }],
            received_at: flow.base_time,
            correlation_id: Uuid::now_v7(),
            origin: None,
        };
        let submitted = if delayed {
            crate::delivery::submit::submit_scheduled_message_input_in_tx(
                &mut tx,
                &req,
                &[],
                None,
                crate::delivery::submit::Author::Owner,
            )
            .await
            .unwrap()
        } else {
            crate::delivery::submit::submit_message_input_in_tx(&mut tx, &req, &[], None, None)
                .await
                .unwrap()
        };
        tx.commit().await.unwrap();
        submitted
    }

    pub(crate) async fn submit_input(
        pool: &PgPool,
        flow: &Flow,
        text: &str,
    ) -> crate::delivery::SubmittedInput {
        submit_with(pool, flow, text, false).await
    }

    async fn submit_delayed_input(
        pool: &PgPool,
        flow: &Flow,
        text: &str,
    ) -> crate::delivery::SubmittedInput {
        submit_with(pool, flow, text, true).await
    }

    async fn dispatch(pool: &PgPool, flow: &Flow) -> crate::delivery::dispatch::DispatchOutcome {
        crate::delivery::dispatch::dispatch_next(
            pool,
            flow.seed.conversation_id,
            gate(),
            Uuid::now_v7(),
        )
        .await
        .unwrap()
    }

    fn run_fact(flow: &Flow, command_id: Uuid, attempt: i32, cut: Option<&str>) -> RunFinished {
        RunFinished {
            adopted: false,
            execution_id: flow.execution.execution_id.to_string(),
            input_command_id: command_id.to_string(),
            duration_ms: 1000,
            machine_time_ms: 0,
            context_tokens: 0,
            context_window_tokens: 0,
            usage: Vec::new(),
            git: None,
            end: RunEnd::Completed as i32,
            error_category: String::new(),
            resolved_fork_cut: cut.map(|cut| ResolvedForkCut {
                cut: Some(ForkCut {
                    harness: "opencode".to_owned(),
                    execution_id: flow.execution.execution_id.to_string(),
                    native_session_id: flow.native_session_id.clone(),
                    cut: cut.to_owned(),
                }),
                dispatch_attempt: attempt as u32,
            }),
        }
    }

    async fn settle_submitted_completed(
        pool: &PgPool,
        flow: &Flow,
        submitted: crate::delivery::SubmittedInput,
        cut: &str,
    ) -> ActiveTurn {
        let crate::delivery::dispatch::DispatchOutcome::Dispatched {
            input_id,
            command_id,
            attempt,
            ..
        } = dispatch(pool, flow).await
        else {
            panic!("input was not dispatched");
        };
        assert_eq!(input_id, submitted.input_id);
        crate::delivery::receipts::apply_input_receipt(
            pool,
            command_id,
            attempt,
            crate::delivery::receipts::InputReceipt::Accepted,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        let now = flow.base_time + chrono::Duration::seconds(10 + submitted.input_seq);
        let mut conn = pool.acquire().await.unwrap();
        crate::runs::start_in_tx(&mut conn, command_id, &flow.reference, now, now)
            .await
            .unwrap();
        let fact = run_fact(flow, command_id, attempt, Some(cut));
        let finished = crate::runs::finish_in_tx(
            &mut conn,
            &fact,
            &flow.reference,
            now,
            now,
            &crate::pricing::PriceBook::default(),
        )
        .await
        .unwrap();
        assert!(finished);
        crate::ingest::record_late_fork_cut_in_tx(
            &mut conn,
            flow.seed.machine_id,
            Some(flow.execution.execution_id),
            &flow.reference,
            &fact,
            true,
        )
        .await
        .unwrap();
        drop(conn);
        crate::delivery::receipts::apply_run_finished(
            pool,
            flow.execution.execution_id,
            command_id,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        ActiveTurn {
            input_id,
            command_id,
            attempt,
            started_at: now,
        }
    }

    pub(crate) async fn settle_completed_turn(
        pool: &PgPool,
        flow: &Flow,
        text: &str,
        cut: &str,
    ) -> ActiveTurn {
        let submitted = submit_input(pool, flow, text).await;
        settle_submitted_completed(pool, flow, submitted, cut).await
    }

    pub(crate) async fn settle_delayed_turn(
        pool: &PgPool,
        flow: &Flow,
        text: &str,
        cut: &str,
    ) -> ActiveTurn {
        let submitted = submit_delayed_input(pool, flow, text).await;
        settle_submitted_completed(pool, flow, submitted, cut).await
    }

    async fn dispatch_accept_start_submitted(
        pool: &PgPool,
        flow: &Flow,
        submitted: crate::delivery::SubmittedInput,
        defer_once: bool,
    ) -> ActiveTurn {
        let (input_id, command_id, mut attempt) = match dispatch(pool, flow).await {
            crate::delivery::dispatch::DispatchOutcome::Dispatched {
                input_id,
                command_id,
                attempt,
                ..
            } => (input_id, command_id, attempt),
            other => panic!("input was not dispatched: {other:?}"),
        };
        assert_eq!(input_id, submitted.input_id);
        if defer_once {
            assert_eq!(attempt, 1);
            let outcome = crate::delivery::receipts::apply_input_receipt(
                pool,
                command_id,
                attempt,
                crate::delivery::receipts::InputReceipt::DispatchDeferred {
                    reason: "capability_missing".to_owned(),
                },
                Uuid::now_v7(),
            )
            .await
            .unwrap();
            assert_eq!(
                outcome,
                crate::delivery::receipts::ApplyOutcome::Applied {
                    input_state: crate::model::InputState::Queued,
                }
            );
            attempt = match dispatch(pool, flow).await {
                crate::delivery::dispatch::DispatchOutcome::Dispatched {
                    input_id: again,
                    command_id: command_again,
                    attempt,
                    ..
                } => {
                    assert_eq!(again, input_id);
                    assert_eq!(command_again, command_id);
                    attempt
                }
                other => panic!("deferred input was not dispatched again: {other:?}"),
            };
            assert!(attempt > 1);
        }
        crate::delivery::receipts::apply_input_receipt(
            pool,
            command_id,
            attempt,
            crate::delivery::receipts::InputReceipt::Accepted,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        let now = flow.base_time + chrono::Duration::seconds(40 + submitted.input_seq);
        let mut conn = pool.acquire().await.unwrap();
        crate::runs::start_in_tx(&mut conn, command_id, &flow.reference, now, now)
            .await
            .unwrap();
        drop(conn);
        ActiveTurn {
            input_id,
            command_id,
            attempt,
            started_at: now,
        }
    }

    pub(crate) async fn dispatch_accept_start_active(
        pool: &PgPool,
        flow: &Flow,
        text: &str,
        defer_once: bool,
    ) -> ActiveTurn {
        let submitted = submit_input(pool, flow, text).await;
        dispatch_accept_start_submitted(pool, flow, submitted, defer_once).await
    }

    pub(crate) async fn dispatch_accept_start_delayed(
        pool: &PgPool,
        flow: &Flow,
        text: &str,
        defer_once: bool,
    ) -> ActiveTurn {
        let submitted = submit_delayed_input(pool, flow, text).await;
        dispatch_accept_start_submitted(pool, flow, submitted, defer_once).await
    }

    pub(crate) async fn finish_active_turn(
        pool: &PgPool,
        flow: &Flow,
        active: &ActiveTurn,
        cut: Option<&str>,
    ) {
        let at = active.started_at;
        let now = at + chrono::Duration::seconds(1);
        let fact = run_fact(flow, active.command_id, active.attempt, cut);
        let mut conn = pool.acquire().await.unwrap();
        let finished = crate::runs::finish_in_tx(
            &mut conn,
            &fact,
            &flow.reference,
            at,
            now,
            &crate::pricing::PriceBook::default(),
        )
        .await
        .unwrap();
        assert!(finished);
        if cut.is_some() {
            crate::ingest::record_late_fork_cut_in_tx(
                &mut conn,
                flow.seed.machine_id,
                Some(flow.execution.execution_id),
                &flow.reference,
                &fact,
                true,
            )
            .await
            .unwrap();
        }
        drop(conn);
        crate::delivery::receipts::apply_run_finished(
            pool,
            flow.execution.execution_id,
            active.command_id,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
    }

    pub(crate) fn side_request(flow: &Flow, input_id: Uuid, attempt: i32) -> NativeSourceRequest {
        NativeSourceRequest::side(
            flow.seed.owner_id,
            flow.seed.conversation_id,
            flow.execution.execution_id,
            flow.execution.generation,
            input_id,
            attempt,
        )
    }

    pub(crate) fn branch_request(flow: &Flow, input_id: Uuid) -> NativeSourceRequest {
        NativeSourceRequest::branch(
            flow.seed.owner_id,
            flow.seed.conversation_id,
            flow.execution.execution_id,
            flow.execution.generation,
            input_id,
        )
    }

    pub(crate) async fn slot_columns(
        pool: &PgPool,
        conversation_id: Uuid,
    ) -> (String, Option<Uuid>, Option<i32>) {
        sqlx::query_as(
            "select run_slot,run_slot_input_id,run_slot_attempt from queue_state where conversation_id=$1",
        )
        .bind(conversation_id)
        .fetch_one(pool)
        .await
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sqlx::PgPool;

    const NATIVE: &str = "native-session-synthetic";
    const TEXT: &str = "identical synthetic text";
    const CUT1: &str = "c2:1111111111111111111111111111111111111111111111111111111111111111";
    const CUT2: &str = "c2:2222222222222222222222222222222222222222222222222222222222222222";
    const CUT3: &str = "c2:3333333333333333333333333333333333333333333333333333333333333333";

    struct History {
        seed: crate::testkit::Seed,
        execution: Uuid,
        m1: Uuid,
        m2: Uuid,
    }

    async fn insert_turn(
        pool: &PgPool,
        history: &History,
        seq: i64,
        feed: i64,
        attempt: i32,
        settled: bool,
        cut: Option<&str>,
    ) -> (Uuid, Uuid) {
        let command = Uuid::now_v7();
        let input = Uuid::now_v7();
        let content = json!([{"type":"text","text":TEXT}]);
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,delivery_state,dispatch_attempt,last_status) \
             values($1,$2,$3,$4,1,'deliver_input',$5,'completed',$6,'accepted')",
        )
        .bind(command)
        .bind(history.seed.machine_id)
        .bind(history.seed.conversation_id)
        .bind(history.execution)
        .bind(json!({"input_id":input,"conversation_id":history.seed.conversation_id,"content":content,"attachment_ids":[]}))
        .bind(attempt)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into inputs(id,conversation_id,owner_id,input_seq,idempotency_key,content,state,command_id,received_at,feed_seq,owner_authored,direct_owner_input) \
             values($1,$2,$3,$4,$5,$6,'accepted',$7,now(),$8,true,true)",
        )
        .bind(input)
        .bind(history.seed.conversation_id)
        .bind(history.seed.owner_id)
        .bind(seq)
        .bind(Uuid::now_v7().to_string())
        .bind(&content)
        .bind(command)
        .bind(feed)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "insert into runs(input_command_id,execution_id,conversation_id,started_at,finished_at,outcome,forced_close) \
             values($1,$2,$3,now(),$4,$5,false)",
        )
        .bind(command)
        .bind(history.execution)
        .bind(history.seed.conversation_id)
        .bind(if settled { Some(chrono::Utc::now()) } else { None })
        .bind(if settled { Some("completed") } else { None::<&str> })
        .execute(pool)
        .await
        .unwrap();
        if let Some(cut) = cut {
            sqlx::query(
                "insert into input_fork_cuts(input_id,command_id,execution_id,harness,native_session_id,cut) \
                 values($1,$2,$3,'pi',$4,$5)",
            )
            .bind(input)
            .bind(command)
            .bind(history.execution)
            .bind(NATIVE)
            .bind(cut)
            .execute(pool)
            .await
            .unwrap();
        }
        (input, command)
    }

    async fn seed_history(pool: &PgPool) -> History {
        let seed = crate::testkit::seed(pool).await;
        sqlx::query("update conversations set harness='pi' where id=$1")
            .bind(seed.conversation_id)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into conversation_derived(conversation_id,activity_state,activity_evidence) \
             values($1,'idle','{\"kind\":\"idle\",\"background_work\":0,\"last_turn_at\":null}')",
        )
        .bind(seed.conversation_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query("update queue_state set hold_reasons='[]',pause_reasons='[]',run_slot='free',run_slot_input_id=null,run_slot_attempt=null where conversation_id=$1")
            .bind(seed.conversation_id)
            .execute(pool)
            .await
            .unwrap();
        let execution = Uuid::now_v7();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state,native_conversation_id) values($1,$2,1,'running',$3)",
        )
        .bind(execution)
        .bind(seed.conversation_id)
        .bind(NATIVE)
        .execute(pool)
        .await
        .unwrap();
        let mut history = History {
            seed,
            execution,
            m1: Uuid::nil(),
            m2: Uuid::nil(),
        };
        history.m1 = insert_turn(pool, &history, 1, 10, 1, true, Some(CUT1))
            .await
            .0;
        history.m2 = insert_turn(pool, &history, 2, 20, 1, true, Some(CUT2))
            .await
            .0;
        history
    }

    async fn branch(
        pool: &PgPool,
        history: &History,
        input: Uuid,
    ) -> Result<NativeSourceSelection, NativeSourceError> {
        let mut conn = pool.acquire().await.unwrap();
        select_native_source_in_tx(
            &mut conn,
            &NativeSourceRequest::branch(
                history.seed.owner_id,
                history.seed.conversation_id,
                history.execution,
                1,
                input,
            ),
        )
        .await
    }

    async fn activate_b(pool: &PgPool, history: &History) -> (Uuid, Uuid) {
        let (input, command) = insert_turn(pool, history, 3, 30, 1, false, None).await;
        sqlx::query(
            "update conversation_derived set activity_state='working',activity_evidence='{\"kind\":\"working\",\"phase\":\"generating\"}' where conversation_id=$1",
        )
        .bind(history.seed.conversation_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "update queue_state set run_slot='running',run_slot_input_id=$2,run_slot_attempt=null,hold_reasons='[{\"reason\":\"run_in_progress\"}]' where conversation_id=$1",
        )
        .bind(history.seed.conversation_id)
        .bind(input)
        .execute(pool)
        .await
        .unwrap();
        (input, command)
    }

    async fn side(
        pool: &PgPool,
        history: &History,
        active: Uuid,
    ) -> Result<NativeSourceSelection, NativeSourceError> {
        let mut conn = pool.acquire().await.unwrap();
        select_native_source_in_tx(
            &mut conn,
            &NativeSourceRequest::side(
                history.seed.owner_id,
                history.seed.conversation_id,
                history.execution,
                1,
                active,
                1,
            ),
        )
        .await
    }

    fn assert_token(token: &str) {
        assert!(token.starts_with("c2:"), "{token}");
        assert_eq!(token.len(), 67, "{token}");
        assert!(
            token[3..]
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "{token}"
        );
    }

    #[tokio::test]
    async fn branch_before_second_of_identical_texts_and_side_through_settled_a() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        // Два хода с одинаковым текстом различаются только идентификаторами и точкой.
        assert!(matches!(
            branch(&pool, &history, history.m1).await,
            Err(NativeSourceError::EmptyBoundary)
        ));
        let branched = branch(&pool, &history, history.m2).await.unwrap();
        assert_eq!(branched.boundary_input_id, history.m2);
        assert_eq!(branched.visible_prefix_input_count, 1);
        assert_token(&branched.token);
        assert!(!format!("{branched:?}").contains(NATIVE));
        assert_eq!(branched.token, CUT2);
        assert!(!format!("{branched:?}").contains(CUT2));
        let again = branch(&pool, &history, history.m2).await.unwrap();
        assert_eq!(again.token, branched.token);
        assert_eq!(branched.grant_evidence_required, GRANT_EVIDENCE_REQUIRED);

        // На простое боковой копии нет: откатываться к M2 как к «последнему живому» нельзя.
        assert!(matches!(
            side(&pool, &history, history.m2).await,
            Err(NativeSourceError::SideNotActive)
        ));

        let (b_input, b_command) = activate_b(&pool, &history).await;
        // Занятый источник ветке не годится, а боковой копии — годится ровно через A=M2.
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::NotIdle)
        ));
        let sided = side(&pool, &history, b_input).await.unwrap();
        assert_eq!(sided.boundary_input_id, history.m2);
        assert_eq!(sided.visible_prefix_input_count, 2);
        assert_eq!(sided.active.unwrap().command_id, b_command);
        assert_token(&sided.token);
        // Тот же граничный ход — тот же ключ воркера байт в байт; цель и активный B различаются полями.
        assert_eq!(sided.token, CUT2);
    }

    #[tokio::test]
    async fn side_never_falls_back_to_older_settled_turn() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        let (b_input, _) = activate_b(&pool, &history).await;
        // Неверная попытка и граница вместо активного хода — отказ, не выбор M1/M2.
        let mut conn = pool.acquire().await.unwrap();
        let wrong_attempt = select_native_source_in_tx(
            &mut conn,
            &NativeSourceRequest::side(
                history.seed.owner_id,
                history.seed.conversation_id,
                history.execution,
                1,
                b_input,
                2,
            ),
        )
        .await;
        assert!(matches!(
            wrong_attempt,
            Err(NativeSourceError::ActiveTurnMismatch)
        ));
        assert!(matches!(
            side(&pool, &history, history.m2).await,
            Err(NativeSourceError::ActiveTurnMismatch)
        ));
        // Позже поставленный ввод после B запрещает границу: откат к M2 недопустим.
        let _later = insert_turn(&pool, &history, 4, 40, 1, true, Some(CUT3)).await;
        sqlx::query("update inputs set state='queued',feed_seq=null where input_seq=4")
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            side(&pool, &history, b_input).await,
            Err(NativeSourceError::LaterTurnExists)
        ));
    }

    #[tokio::test]
    async fn wrong_owner_stale_execution_and_conflicted_cut_are_refused() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        let other_owner = Uuid::now_v7();
        sqlx::query("insert into owners(id) values($1)")
            .bind(other_owner)
            .execute(&pool)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let foreign = select_native_source_in_tx(
            &mut conn,
            &NativeSourceRequest::branch(
                other_owner,
                history.seed.conversation_id,
                history.execution,
                1,
                history.m2,
            ),
        )
        .await;
        assert!(matches!(foreign, Err(NativeSourceError::NotFound)));
        let stale = select_native_source_in_tx(
            &mut conn,
            &NativeSourceRequest::branch(
                history.seed.owner_id,
                history.seed.conversation_id,
                history.execution,
                2,
                history.m2,
            ),
        )
        .await;
        assert!(matches!(stale, Err(NativeSourceError::StaleExecution)));
        sqlx::query("update input_fork_cuts set conflicted=true where input_id=$1")
            .bind(history.m2)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::ConflictedCut)
        ));
    }

    #[tokio::test]
    async fn attachment_steer_background_and_compaction_are_refused() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        // Вложение в выбранном ходе: точка есть, но обычнОго текстового хода нет.
        let attachment = Uuid::now_v7();
        sqlx::query("update inputs set content=$2 where id=$1")
            .bind(history.m2)
            .bind(json!([{"type":"attachment","attachment_id":attachment}]))
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::UnsupportedInput)
        ));

        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        let command: Uuid = sqlx::query_scalar("select command_id from inputs where id=$1")
            .bind(history.m2)
            .fetch_one(&pool)
            .await
            .unwrap();
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state,target_command_id) values($1,$2,$3,'steer_input','{}','pending',$4)",
        )
        .bind(Uuid::now_v7())
        .bind(history.seed.machine_id)
        .bind(history.seed.conversation_id)
        .bind(command)
        .execute(&pool)
        .await
        .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::AmbiguousTurn)
        ));

        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        sqlx::query(
            "insert into background_tasks(conversation_id,task_id,execution_id,generation,source_revision,kind,description,state,started_at) values($1,'task-1',$2,1,1,'bash','synthetic','running',now())",
        )
        .bind(history.seed.conversation_id)
        .bind(history.execution)
        .execute(&pool)
        .await
        .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::BackgroundWork)
        ));

        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        sqlx::query("insert into compactions(id,conversation_id,execution_id,trigger) values($1,$2,$3,'auto')")
            .bind(Uuid::now_v7())
            .bind(history.seed.conversation_id)
            .bind(history.execution)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::CompactionPresent)
        ));
    }

    #[tokio::test]
    async fn open_decision_and_rewind_fence_are_refused() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        sqlx::query(
            "insert into requests(id,conversation_id,execution_id,generation,kind,native_request_id,state,request_payload) values($1,$2,$3,1,'permission','req-1','open','{}')",
        )
        .bind(Uuid::now_v7())
        .bind(history.seed.conversation_id)
        .bind(history.execution)
        .execute(&pool)
        .await
        .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::OpenDecision)
        ));

        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        sqlx::query(
            "insert into conversation_rewinds(id,conversation_id,input_id,cut_input_id,from_seq,fence_generation,excerpt,restore_text,state,created_seq) values($1,$2,$3,$3,20,1,'','synthetic','seeded',100)",
        )
        .bind(Uuid::now_v7())
        .bind(history.seed.conversation_id)
        .bind(history.m2)
        .execute(&pool)
        .await
        .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::RewindFenced)
        ));
    }

    #[tokio::test]
    async fn opencode_harness_branch_is_selectable() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        sqlx::query("update conversations set harness='opencode' where id=$1")
            .bind(history.seed.conversation_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("update input_fork_cuts set harness='opencode' where input_id in ($1,$2)")
            .bind(history.m1)
            .bind(history.m2)
            .execute(&pool)
            .await
            .unwrap();
        let branched = branch(&pool, &history, history.m2).await.unwrap();
        assert_eq!(branched.harness, "opencode");
        assert_token(&branched.token);
    }

    #[tokio::test]
    async fn malformed_worker_keys_and_broken_lineage_are_refused() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        // Устаревший, верхний регистр, нулевой и короткий ключи не пересчитываются в «похожие».
        for bad in [
            "cut-before-m3".to_owned(),
            format!("c2:{}", "A".repeat(64)),
            format!("c2:{}", "0".repeat(64)),
            "c2:abc".to_owned(),
        ] {
            sqlx::query("update input_fork_cuts set cut=$2 where input_id=$1")
                .bind(history.m2)
                .bind(&bad)
                .execute(&pool)
                .await
                .unwrap();
            assert!(
                matches!(
                    branch(&pool, &history, history.m2).await,
                    Err(NativeSourceError::CutMismatch)
                ),
                "key {bad}"
            );
        }
        sqlx::query("update input_fork_cuts set cut=$2 where input_id=$1")
            .bind(history.m2)
            .bind(CUT2)
            .execute(&pool)
            .await
            .unwrap();
        // Сирота после удаления родителя: родителя нет, но глубина говорит, что первичности нет.
        sqlx::query("update conversations set spawn_depth=1 where id=$1")
            .bind(history.seed.conversation_id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::UnsupportedSource)
        ));
        sqlx::query("update conversations set spawn_depth=0 where id=$1")
            .bind(history.seed.conversation_id)
            .execute(&pool)
            .await
            .unwrap();
        // Упавшее ожидаемое исполнение не годится ни ветке, ни копии.
        sqlx::query("update executions set state='failed' where id=$1")
            .bind(history.execution)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::StaleExecution)
        ));
        sqlx::query("update executions set state='running' where id=$1")
            .bind(history.execution)
            .execute(&pool)
            .await
            .unwrap();
        // Команда чужого ввода в полезной нагрузке: содержание совпадает, личность — нет.
        sqlx::query("update commands set payload=jsonb_set(payload,'{input_id}',to_jsonb($2::text)) where id=(select command_id from inputs where id=$1)")
            .bind(history.m2)
            .bind(Uuid::now_v7().to_string())
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::UnsupportedInput)
        ));
    }

    #[tokio::test]
    async fn active_turn_with_a_cut_is_refused() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        let (b_input, b_command) = activate_b(&pool, &history).await;
        sqlx::query(
            "insert into input_fork_cuts(input_id,command_id,execution_id,harness,native_session_id,cut) values($1,$2,$3,'pi',$4,$5)",
        )
        .bind(b_input)
        .bind(b_command)
        .bind(history.execution)
        .bind(NATIVE)
        .bind(CUT3)
        .execute(&pool)
        .await
        .unwrap();
        assert!(matches!(
            side(&pool, &history, b_input).await,
            Err(NativeSourceError::ActiveTurnMismatch)
        ));
    }

    async fn real_settled_turn(
        pool: &PgPool,
        seed: &crate::testkit::Seed,
        execution: &crate::executions::StartedExecution,
        text: &str,
        cut: &str,
    ) -> (Uuid, Uuid, i32) {
        use canterlot_proto::worker::v1::{ForkCut, ResolvedForkCut, RunEnd, RunFinished};

        let reference = crate::blocks::ExecutionRef {
            execution_id: execution.execution_id,
            conversation_id: seed.conversation_id,
            machine_id: seed.machine_id,
        };
        let mut tx = crate::db::begin(pool).await.unwrap();
        let submitted = crate::delivery::submit::submit_message_input_in_tx(
            &mut tx,
            &crate::delivery::SubmitInput {
                owner_id: seed.owner_id,
                conversation_id: seed.conversation_id,
                idempotency_key: Uuid::now_v7().to_string(),
                content: vec![crate::delivery::ContentBlock::Text {
                    text: text.to_owned(),
                }],
                received_at: chrono::Utc::now(),
                correlation_id: Uuid::now_v7(),
                origin: None,
            },
            &[],
            None,
            None,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let outcome = crate::delivery::dispatch::dispatch_next(
            pool,
            seed.conversation_id,
            crate::delivery::dispatch::GateInputs {
                machine_available: true,
                machine_reconciled: true,
                session_capabilities: vec!["pilot_v1".to_owned()],
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        let crate::delivery::dispatch::DispatchOutcome::Dispatched {
            input_id,
            command_id,
            attempt,
            ..
        } = outcome
        else {
            panic!("input was not dispatched: {outcome:?}");
        };
        assert_eq!(input_id, submitted.input_id);
        crate::delivery::receipts::apply_input_receipt(
            pool,
            command_id,
            attempt,
            crate::delivery::receipts::InputReceipt::Accepted,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        let now = chrono::Utc::now();
        let mut conn = pool.acquire().await.unwrap();
        crate::runs::start_in_tx(&mut conn, command_id, &reference, now, now)
            .await
            .unwrap();
        let fact = RunFinished {
            adopted: false,
            execution_id: execution.execution_id.to_string(),
            input_command_id: command_id.to_string(),
            duration_ms: 1000,
            machine_time_ms: 0,
            context_tokens: 0,
            context_window_tokens: 0,
            usage: Vec::new(),
            git: None,
            end: RunEnd::Completed as i32,
            error_category: String::new(),
            resolved_fork_cut: Some(ResolvedForkCut {
                cut: Some(ForkCut {
                    harness: "pi".to_owned(),
                    execution_id: execution.execution_id.to_string(),
                    native_session_id: NATIVE.to_owned(),
                    cut: cut.to_owned(),
                }),
                dispatch_attempt: attempt as u32,
            }),
        };
        let finished_newly = crate::runs::finish_in_tx(
            &mut conn,
            &fact,
            &reference,
            now,
            now,
            &crate::pricing::PriceBook::default(),
        )
        .await
        .unwrap();
        assert!(finished_newly);
        crate::ingest::record_late_fork_cut_in_tx(
            &mut conn,
            seed.machine_id,
            Some(execution.execution_id),
            &reference,
            &fact,
            true,
        )
        .await
        .unwrap();
        drop(conn);
        crate::delivery::receipts::apply_run_finished(
            pool,
            execution.execution_id,
            command_id,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        (input_id, command_id, attempt)
    }

    /// Реальный путь хаба (подача, выдача, принятие, старт и финал хода, поздняя точка,
    /// освобождение слота и пересчёт активности) даёт выбираемую границу: синтетические
    /// SQL-ходы не должны скрывать отказ на настоящих записях.
    #[tokio::test]
    async fn real_hub_turns_are_selectable_for_branch() {
        let pool = crate::testkit::db().await;
        let seed = crate::testkit::seed(&pool).await;
        sqlx::query("update conversations set harness='pi' where id=$1")
            .bind(seed.conversation_id)
            .execute(&pool)
            .await
            .unwrap();
        let started =
            crate::executions::start(&pool, seed.owner_id, seed.conversation_id, Uuid::now_v7())
                .await
                .unwrap();
        for state in [
            crate::model::ExecutionState::Starting,
            crate::model::ExecutionState::Running,
        ] {
            crate::executions::set_state(&pool, started.execution_id, state, None, Uuid::now_v7())
                .await
                .unwrap();
        }
        sqlx::query("update executions set native_conversation_id=$2 where id=$1")
            .bind(started.execution_id)
            .bind(NATIVE)
            .execute(&pool)
            .await
            .unwrap();
        let (_m1, _, _) = real_settled_turn(&pool, &seed, &started, TEXT, CUT1).await;
        let (m2, _, _) = real_settled_turn(&pool, &seed, &started, TEXT, CUT2).await;
        let thresholds =
            crate::activity::Thresholds::from(&crate::config::ActivityConfig::default());
        crate::activity::refresh_live(
            &pool,
            seed.conversation_id,
            &thresholds,
            std::time::Duration::from_secs(60),
            false,
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let selected = select_native_source_in_tx(
            &mut conn,
            &NativeSourceRequest::branch(
                seed.owner_id,
                seed.conversation_id,
                started.execution_id,
                started.generation,
                m2,
            ),
        )
        .await
        .unwrap();
        assert_eq!(selected.boundary_input_id, m2);
        assert_eq!(selected.visible_prefix_input_count, 1);
        assert_eq!(selected.token, CUT2);
        assert!(!format!("{selected:?}").contains(CUT2));
    }

    #[tokio::test]
    async fn real_opencode_side_selection_uses_running_slot_without_attempt_column() {
        let pool = crate::testkit::db().await;
        let flow = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let a = test_flow::settle_completed_turn(&pool, &flow, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &flow, TEXT, false).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;

        let (slot, slot_input, slot_attempt) =
            test_flow::slot_columns(&pool, flow.seed.conversation_id).await;
        assert_eq!(slot, "running");
        assert_eq!(slot_input, Some(b.input_id));
        assert_eq!(slot_attempt, None);
        let (activity, evidence): (String, sqlx::types::Json<serde_json::Value>) = sqlx::query_as(
            "select activity_state,activity_evidence from conversation_derived where conversation_id=$1",
        )
        .bind(flow.seed.conversation_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(activity, "working");
        assert_eq!(evidence.0["kind"], "working");
        let b_finished: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("select finished_at from runs where input_command_id=$1")
                .bind(b.command_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(b_finished, None);
        let a_cut: String = sqlx::query_scalar("select cut from input_fork_cuts where input_id=$1")
            .bind(a.input_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(a_cut, CUT1);

        let mut tx = crate::db::begin(&pool).await.unwrap();
        let selected = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&flow, b.input_id, b.attempt),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(selected.purpose, NativeSourcePurposeKind::Side);
        assert_eq!(selected.harness, "opencode");
        assert_eq!(selected.boundary_input_id, a.input_id);
        assert_eq!(selected.boundary_command_id, a.command_id);
        assert_eq!(selected.boundary_dispatch_attempt, a.attempt);
        assert_eq!(selected.visible_prefix_input_count, 1);
        assert_eq!(selected.token, CUT1);
        let active = selected.active.unwrap();
        assert_eq!(active.input_id, b.input_id);
        assert_eq!(active.command_id, b.command_id);
        assert_eq!(active.dispatch_attempt, b.attempt);
        assert_token(&selected.token);
        assert!(!format!("{selected:?}").contains(CUT1));

        let mut tx = crate::db::begin(&pool).await.unwrap();
        let busy_branch =
            select_native_source_in_tx(&mut tx, &test_flow::branch_request(&flow, b.input_id))
                .await;
        tx.rollback().await.unwrap();
        assert!(matches!(busy_branch, Err(NativeSourceError::NotIdle)));
    }

    #[tokio::test]
    async fn delayed_owner_inputs_are_not_direct_for_side_boundary_prefix_and_branch() {
        let pool = crate::testkit::db().await;

        let delayed_b_flow = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &delayed_b_flow, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, delayed_b_flow.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_delayed(&pool, &delayed_b_flow, TEXT, false).await;
        test_flow::refresh_activity(&pool, delayed_b_flow.seed.conversation_id).await;
        let (origin_null, owner_authored, direct): (bool, bool, bool) = sqlx::query_as(
            "select origin is null,owner_authored,direct_owner_input from inputs where id=$1",
        )
        .bind(b.input_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(origin_null && owner_authored && !direct);
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let delayed_b = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&delayed_b_flow, b.input_id, b.attempt),
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(
            delayed_b,
            Err(NativeSourceError::UnsupportedInput)
        ));

        let delayed_a_flow = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_delayed_turn(&pool, &delayed_a_flow, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, delayed_a_flow.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &delayed_a_flow, TEXT, false).await;
        test_flow::refresh_activity(&pool, delayed_a_flow.seed.conversation_id).await;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let delayed_boundary = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&delayed_a_flow, b.input_id, b.attempt),
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(
            delayed_boundary,
            Err(NativeSourceError::UnsupportedInput)
        ));
        test_flow::finish_active_turn(&pool, &delayed_a_flow, &b, Some(CUT2)).await;
        test_flow::refresh_activity(&pool, delayed_a_flow.seed.conversation_id).await;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let delayed_prefix = select_native_source_in_tx(
            &mut tx,
            &test_flow::branch_request(&delayed_a_flow, b.input_id),
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(
            delayed_prefix,
            Err(NativeSourceError::UnsupportedInput)
        ));

        let delayed_n_flow = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &delayed_n_flow, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, delayed_n_flow.seed.conversation_id).await;
        let n = test_flow::settle_delayed_turn(&pool, &delayed_n_flow, TEXT, CUT2).await;
        test_flow::refresh_activity(&pool, delayed_n_flow.seed.conversation_id).await;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let delayed_branch = select_native_source_in_tx(
            &mut tx,
            &test_flow::branch_request(&delayed_n_flow, n.input_id),
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(
            delayed_branch,
            Err(NativeSourceError::UnsupportedInput)
        ));
    }

    #[tokio::test]
    async fn side_selection_requires_attempt_from_locked_accepted_deliver_input() {
        let pool = crate::testkit::db().await;
        let flow = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &flow, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &flow, TEXT, true).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        assert!(b.attempt > 1);
        assert_eq!(b.attempt, 2);
        let (slot, slot_input, slot_attempt) =
            test_flow::slot_columns(&pool, flow.seed.conversation_id).await;
        assert_eq!(slot, "running");
        assert_eq!(slot_input, Some(b.input_id));
        assert_eq!(slot_attempt, None);
        let stored_attempt: i32 =
            sqlx::query_scalar("select dispatch_attempt from commands where id=$1")
                .bind(b.command_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored_attempt, 2);

        let mut tx = crate::db::begin(&pool).await.unwrap();
        let selected = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&flow, b.input_id, b.attempt),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(selected.active.unwrap().dispatch_attempt, 2);

        for stale in [1, 3] {
            let mut tx = crate::db::begin(&pool).await.unwrap();
            let rejected = select_native_source_in_tx(
                &mut tx,
                &test_flow::side_request(&flow, b.input_id, stale),
            )
            .await;
            tx.rollback().await.unwrap();
            assert!(
                matches!(rejected, Err(NativeSourceError::ActiveTurnMismatch)),
                "attempt {stale}: {rejected:?}"
            );
        }
    }

    #[tokio::test]
    async fn side_and_branch_reject_invalid_slot_shapes_wrong_b_and_bad_active_run() {
        let pool = crate::testkit::db().await;
        let flow = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let a = test_flow::settle_completed_turn(&pool, &flow, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        // Свободный слот с ненулевой попыткой — невозможная форма, а не простой.
        sqlx::query(
            "update queue_state set run_slot='free',run_slot_input_id=null,run_slot_attempt=1 where conversation_id=$1",
        )
        .bind(flow.seed.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let invalid_idle =
            select_native_source_in_tx(&mut tx, &test_flow::branch_request(&flow, a.input_id))
                .await;
        tx.rollback().await.unwrap();
        assert!(matches!(invalid_idle, Err(NativeSourceError::NotIdle)));
        sqlx::query("update queue_state set run_slot_attempt=null where conversation_id=$1")
            .bind(flow.seed.conversation_id)
            .execute(&pool)
            .await
            .unwrap();

        let b = test_flow::dispatch_accept_start_active(&pool, &flow, TEXT, false).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        // Чужой активный ввод вместо B.
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let wrong_b = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&flow, a.input_id, a.attempt),
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(
            wrong_b,
            Err(NativeSourceError::ActiveTurnMismatch)
        ));

        for sql in [
            "update runs set outcome='failed' where input_command_id=$1",
            "update runs set forced_close=true where input_command_id=$1",
            "update runs set finished_at=now(),outcome='completed' where input_command_id=$1",
        ] {
            sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
                .bind(b.command_id)
                .execute(&pool)
                .await
                .unwrap();
            let mut tx = crate::db::begin(&pool).await.unwrap();
            let rejected = select_native_source_in_tx(
                &mut tx,
                &test_flow::side_request(&flow, b.input_id, b.attempt),
            )
            .await;
            tx.rollback().await.unwrap();
            assert!(
                matches!(rejected, Err(NativeSourceError::ActiveTurnMismatch)),
                "{sql}: {rejected:?}"
            );
        }
        sqlx::query(
            "update runs set outcome=null,forced_close=false,finished_at=null where input_command_id=$1",
        )
        .bind(b.command_id)
        .execute(&pool)
        .await
        .unwrap();
        let other =
            crate::testkit::seed_conversation(&pool, flow.seed.owner_id, flow.seed.machine_id)
                .await;
        sqlx::query("update runs set conversation_id=$2 where input_command_id=$1")
            .bind(b.command_id)
            .bind(other)
            .execute(&pool)
            .await
            .unwrap();
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let mismatched_run = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&flow, b.input_id, b.attempt),
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(
            mismatched_run,
            Err(NativeSourceError::ActiveTurnMismatch)
        ));
        sqlx::query("update runs set conversation_id=$2 where input_command_id=$1")
            .bind(b.command_id)
            .bind(flow.seed.conversation_id)
            .execute(&pool)
            .await
            .unwrap();

        // Ненулевая попытка у running и dispatching без попытки — испорченные формы.
        for (slot, attempt) in [("running", Some(1)), ("dispatching", None)] {
            sqlx::query(
                "update queue_state set run_slot=$2,run_slot_input_id=$3,run_slot_attempt=$4 where conversation_id=$1",
            )
            .bind(flow.seed.conversation_id)
            .bind(slot)
            .bind(b.input_id)
            .bind(attempt)
            .execute(&pool)
            .await
            .unwrap();
            let mut tx = crate::db::begin(&pool).await.unwrap();
            let rejected = select_native_source_in_tx(
                &mut tx,
                &test_flow::side_request(&flow, b.input_id, b.attempt),
            )
            .await;
            tx.rollback().await.unwrap();
            assert!(
                matches!(rejected, Err(NativeSourceError::ActiveTurnMismatch)),
                "{slot}/{attempt:?}: {rejected:?}"
            );
        }
        sqlx::query(
            "update queue_state set run_slot='running',run_slot_input_id=$2,run_slot_attempt=null where conversation_id=$1",
        )
        .bind(flow.seed.conversation_id)
        .bind(b.input_id)
        .execute(&pool)
        .await
        .unwrap();
        let mut tx = crate::db::begin(&pool).await.unwrap();
        assert!(
            select_native_source_in_tx(
                &mut tx,
                &test_flow::side_request(&flow, b.input_id, b.attempt)
            )
            .await
            .is_ok()
        );
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn side_selection_rejects_terminal_b_steer_competing_work_and_pause() {
        let pool = crate::testkit::db().await;

        let terminal = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &terminal, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, terminal.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &terminal, TEXT, false).await;
        test_flow::refresh_activity(&pool, terminal.seed.conversation_id).await;
        test_flow::finish_active_turn(&pool, &terminal, &b, None).await;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let finished_b = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&terminal, b.input_id, b.attempt),
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(finished_b, Err(NativeSourceError::SideNotActive)));

        let steered = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &steered, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, steered.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &steered, TEXT, false).await;
        test_flow::refresh_activity(&pool, steered.seed.conversation_id).await;
        let queued = test_flow::submit_input(&pool, &steered, "steer me").await;
        crate::delivery::control::request_send_now(
            &pool,
            steered.seed.owner_id,
            steered.seed.conversation_id,
            queued.input_id,
            &Uuid::now_v7().to_string(),
            Uuid::now_v7(),
            &[crate::session::CAPABILITY_SEND_NOW_V1.to_owned()],
        )
        .await
        .unwrap();
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let steered_b = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&steered, b.input_id, b.attempt),
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(steered_b, Err(NativeSourceError::LaterTurnExists)));

        let steer_target = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &steer_target, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, steer_target.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &steer_target, TEXT, false).await;
        test_flow::refresh_activity(&pool, steer_target.seed.conversation_id).await;
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state,target_command_id) values($1,$2,$3,'steer_input','{}','pending',$4)",
        )
        .bind(Uuid::now_v7())
        .bind(steer_target.seed.machine_id)
        .bind(steer_target.seed.conversation_id)
        .bind(b.command_id)
        .execute(&pool)
        .await
        .unwrap();
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let steered_b = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&steer_target, b.input_id, b.attempt),
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(steered_b, Err(NativeSourceError::AmbiguousTurn)));

        let competing = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &competing, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, competing.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &competing, TEXT, false).await;
        test_flow::refresh_activity(&pool, competing.seed.conversation_id).await;
        let _queued = test_flow::submit_input(&pool, &competing, "waiting behind B").await;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let later = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&competing, b.input_id, b.attempt),
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(later, Err(NativeSourceError::LaterTurnExists)));

        let paused = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &paused, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, paused.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &paused, TEXT, false).await;
        test_flow::refresh_activity(&pool, paused.seed.conversation_id).await;
        let run = crate::blocks::ExecutionRef {
            execution_id: paused.execution.execution_id,
            conversation_id: paused.seed.conversation_id,
            machine_id: paused.seed.machine_id,
        };
        crate::db::in_tx(&pool, move |conn| {
            Box::pin(async move {
                crate::delivery::control::on_session_stuck_in_tx(&mut *conn, &run, Uuid::now_v7())
                    .await
            })
        })
        .await
        .unwrap();
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let paused_b = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&paused, b.input_id, b.attempt),
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(paused_b, Err(NativeSourceError::PausedOrHeldWork)));
    }

    #[tokio::test]
    async fn side_selection_locks_active_rows_and_works_with_nullable_run_join() {
        let pool = crate::testkit::db().await;
        let flow = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &flow, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &flow, TEXT, false).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;

        let mut tx = crate::db::begin(&pool).await.unwrap();
        let selected = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&flow, b.input_id, b.attempt),
        )
        .await
        .unwrap();
        assert_eq!(selected.active.unwrap().input_id, b.input_id);
        let mut other = pool.acquire().await.unwrap();
        for (sql, id) in [
            (
                "select conversation_id from queue_state where conversation_id=$1 for update nowait",
                flow.seed.conversation_id,
            ),
            (
                "select id from inputs where id=$1 for update nowait",
                b.input_id,
            ),
            (
                "select id from commands where id=$1 for update nowait",
                b.command_id,
            ),
        ] {
            let error = sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
                .bind(id)
                .execute(&mut *other)
                .await
                .expect_err(sql);
            assert!(
                matches!(error, sqlx::Error::Database(ref db) if db.code().as_deref() == Some("55P03")),
                "{sql}: {error:?}"
            );
        }
        tx.rollback().await.unwrap();
        for (sql, id) in [
            (
                "select conversation_id from queue_state where conversation_id=$1 for update nowait",
                flow.seed.conversation_id,
            ),
            (
                "select id from inputs where id=$1 for update nowait",
                b.input_id,
            ),
            (
                "select id from commands where id=$1 for update nowait",
                b.command_id,
            ),
        ] {
            sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
                .bind(id)
                .execute(&mut *other)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn prefix_rejects_unsupported_missing_mistyped_and_unsettled_inherited_turns() {
        let pool = crate::testkit::db().await;

        async fn command_of(pool: &PgPool, input: Uuid) -> Uuid {
            sqlx::query_scalar("select command_id from inputs where id=$1")
                .bind(input)
                .fetch_one(pool)
                .await
                .unwrap()
        }

        let history = seed_history(&pool).await;
        let command = command_of(&pool, history.m1).await;
        sqlx::query("update commands set payload=payload-'input_id' where id=$1")
            .bind(command)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::UnsupportedInput)
        ));

        let history = seed_history(&pool).await;
        let command = command_of(&pool, history.m1).await;
        sqlx::query("update commands set payload=payload-'conversation_id' where id=$1")
            .bind(command)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::UnsupportedInput)
        ));

        let history = seed_history(&pool).await;
        let command = command_of(&pool, history.m1).await;
        let numeric = json!([{"type":"text","text":123}]);
        sqlx::query("update inputs set content=$2 where id=$1")
            .bind(history.m1)
            .bind(&numeric)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "update commands set payload=jsonb_set(payload,'{content}',$2::jsonb) where id=$1",
        )
        .bind(command)
        .bind(&numeric)
        .execute(&pool)
        .await
        .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::UnsupportedInput)
        ));

        let history = seed_history(&pool).await;
        let other_owner = Uuid::now_v7();
        sqlx::query("insert into owners(id) values($1)")
            .bind(other_owner)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("update inputs set owner_id=$2 where id=$1")
            .bind(history.m1)
            .bind(other_owner)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::UnsupportedInput)
        ));

        let history = seed_history(&pool).await;
        let command = command_of(&pool, history.m1).await;
        sqlx::query("update commands set execution_generation=2 where id=$1")
            .bind(command)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::UnsupportedInput)
        ));

        let history = seed_history(&pool).await;
        sqlx::query("delete from input_fork_cuts where input_id=$1")
            .bind(history.m1)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::MissingCut)
        ));

        let history = seed_history(&pool).await;
        sqlx::query("update input_fork_cuts set conflicted=true where input_id=$1")
            .bind(history.m1)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::ConflictedCut)
        ));

        let history = seed_history(&pool).await;
        sqlx::query(
            "update input_fork_cuts set native_session_id='other-native' where input_id=$1",
        )
        .bind(history.m1)
        .execute(&pool)
        .await
        .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::CutMismatch)
        ));

        for sql in [
            "update runs set outcome='failed' where input_command_id=$1",
            "update runs set forced_close=true where input_command_id=$1",
            "delete from runs where input_command_id=$1",
        ] {
            let history = seed_history(&pool).await;
            let command = command_of(&pool, history.m1).await;
            sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
                .bind(command)
                .execute(&pool)
                .await
                .unwrap();
            assert!(
                matches!(
                    branch(&pool, &history, history.m2).await,
                    Err(NativeSourceError::TurnNotSettled)
                ),
                "{sql}"
            );
        }

        let history = seed_history(&pool).await;
        let command = command_of(&pool, history.m1).await;
        let other_conversation = crate::testkit::seed_conversation(
            &pool,
            history.seed.owner_id,
            history.seed.machine_id,
        )
        .await;
        sqlx::query("update runs set conversation_id=$2 where input_command_id=$1")
            .bind(command)
            .bind(other_conversation)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            branch(&pool, &history, history.m2).await,
            Err(NativeSourceError::AmbiguousTurn)
        ));
    }
}
