//! Долговечная защита родной копии: неизменяемая привязка ребёнка к точному выбору
//! источника и запрет любого обычного пути для отмеченного ребёнка.
//!
//! Регистрация — только внутренняя запись для будущей выдачи: она не создаёт
//! исполнений и команд, не разрешает копирование и не заменяет доказательства
//! `GRANT_EVIDENCE_REQUIRED`. Успешная регистрация означает лишь, что в одной
//! транзакции выбор источника перепроверен заново, ребёнок пуст (ни исполнений,
//! ни вводов, ни незавершённых команд) и привязка записана неизменяемо. Дальше
//! обычный путь для этого ребёнка закрыт полностью: старт, возобновление,
//! пробуждение, ввод, вливание, автоматическая работа, выдача, захват команды
//! на отправку и откат в текстовую ветку. Запрет не зависит от того, жив ли ещё
//! источник, удалён ли он и потеряна ли способность машины: строки достаточно.
//!
//! Отсутствие привязки — «нет защиты», а не «нет разрешения»: поздняя выдача
//! обязана отдельно получить доказательства воркера. Ошибки `Protected` потому
//! и названы отдельно от любых отказов выдачи.

use sha2::{Digest, Sha256};
use sqlx::{Connection, PgConnection, Row};
use thiserror::Error;
use uuid::Uuid;

use crate::native_source::{
    NativeSourceError, NativeSourcePurposeKind, NativeSourceRequest, NativeSourceSelection,
    select_native_source_in_tx,
};

/// Версия канонического рецепта: домен отпечатка и строки полей фиксированы кодом.
const RECIPE_DOMAIN: &str = "guarded-copy-recipe-v1";

/// Запрос регистрации: доверенный вызывающий передаёт выбор и ребёнка, но выбор
/// ниже не принимается на веру — он пересчитывается внутри транзакции регистрации.
#[derive(Debug, Clone)]
pub struct RegisterGuardedCopy {
    pub child_conversation_id: Uuid,
    pub selection: NativeSourceSelection,
}

/// Неизменяемая привязка. Ключ воркера не попадает в `Debug`: он нужен только
/// поздней выдаче в исходном виде.
#[derive(Clone, PartialEq, Eq)]
pub struct GuardedCopyBinding {
    pub child_conversation_id: Uuid,
    pub purpose: NativeSourcePurposeKind,
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub source_conversation_id: Uuid,
    pub harness: String,
    pub expected_execution_id: Uuid,
    pub expected_generation: i64,
    pub accepting_execution_id: Uuid,
    pub accepting_generation: i64,
    pub boundary_input_id: Uuid,
    pub boundary_command_id: Uuid,
    pub boundary_dispatch_attempt: i32,
    pub boundary_input_seq: i64,
    pub boundary_feed_seq: i64,
    pub worker_cut_key: String,
    pub visible_prefix_input_count: i64,
    pub active_input_id: Option<Uuid>,
    pub active_command_id: Option<Uuid>,
    pub active_dispatch_attempt: Option<i32>,
    pub active_input_seq: Option<i64>,
    pub active_feed_seq: Option<i64>,
    pub policy_model: String,
    pub policy_effort: String,
    pub policy_permission_mode: String,
    pub policy_instruction_profile: String,
    pub policy_instruction_revision: Option<i64>,
    /// Отпечаток рабочего каталога ребёнка: сам путь не хранится, а его
    /// каноничность по-прежнему обязана доказать поздняя выдача воркера.
    pub workdir_digest: String,
    pub policy_digest: String,
    /// Ревизия настроек ребёнка на момент привязки: отдельная величина от
    /// ревизии пресета, входит в отпечаток политики.
    pub policy_settings_rev: i64,
    pub recipe_digest: String,
}

impl std::fmt::Debug for GuardedCopyBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuardedCopyBinding")
            .field("child_conversation_id", &self.child_conversation_id)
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
            .field("worker_cut_key", &"<redacted>")
            .field(
                "visible_prefix_input_count",
                &self.visible_prefix_input_count,
            )
            .field("active_input_id", &self.active_input_id)
            .field("active_command_id", &self.active_command_id)
            .field("active_dispatch_attempt", &self.active_dispatch_attempt)
            .field("active_input_seq", &self.active_input_seq)
            .field("active_feed_seq", &self.active_feed_seq)
            .field("policy_model", &self.policy_model)
            .field("policy_effort", &self.policy_effort)
            .field("policy_permission_mode", &self.policy_permission_mode)
            .field(
                "policy_instruction_profile",
                &self.policy_instruction_profile,
            )
            .field(
                "policy_instruction_revision",
                &self.policy_instruction_revision,
            )
            .field("workdir_digest", &self.workdir_digest)
            .field("policy_digest", &self.policy_digest)
            .field("policy_settings_rev", &self.policy_settings_rev)
            .field("recipe_digest", &self.recipe_digest)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Error)]
pub enum GuardedCopyError {
    #[error("invalid guarded copy registration request")]
    InvalidRequest,
    #[error("selection does not match the reselected source")]
    SelectionMismatch,
    #[error("child conversation is not found for this owner")]
    ChildNotFound,
    #[error("child conversation does not match the selected source")]
    ChildMismatch,
    /// У ребёнка уже есть материал обычного пути: регистрация не отбирает его задним числом.
    #[error("child already has claimable legacy material")]
    ClaimableLegacy,
    /// Ребёнок уже привязан иначе: существующая привязка не переписывается.
    #[error("child is already bound incompatibly")]
    IncompatibleBinding,
    /// Ребёнок защищён: обычный путь запрещён независимо от источника и способностей.
    #[error("conversation is a protected guarded copy")]
    Protected,
    #[error(transparent)]
    Source(#[from] NativeSourceError),
    #[error("database error")]
    Db(#[from] sqlx::Error),
}

impl From<GuardedCopyError> for sqlx::Error {
    fn from(error: GuardedCopyError) -> Self {
        match error {
            GuardedCopyError::Db(error) => error,
            GuardedCopyError::Protected => {
                sqlx::Error::Protocol("guarded copy is protected".into())
            }
            other => sqlx::Error::Protocol(other.to_string()),
        }
    }
}

fn binding_from_row(row: &sqlx::postgres::PgRow) -> Result<GuardedCopyBinding, sqlx::Error> {
    Ok(GuardedCopyBinding {
        child_conversation_id: row.try_get("child_conversation_id")?,
        purpose: match row.try_get::<String, _>("purpose")?.as_str() {
            "side" => NativeSourcePurposeKind::Side,
            _ => NativeSourcePurposeKind::Branch,
        },
        owner_id: row.try_get("owner_id")?,
        machine_id: row.try_get("machine_id")?,
        source_conversation_id: row.try_get("source_conversation_id")?,
        harness: row.try_get("harness")?,
        expected_execution_id: row.try_get("expected_execution_id")?,
        expected_generation: row.try_get("expected_generation")?,
        accepting_execution_id: row.try_get("accepting_execution_id")?,
        accepting_generation: row.try_get("accepting_generation")?,
        boundary_input_id: row.try_get("boundary_input_id")?,
        boundary_command_id: row.try_get("boundary_command_id")?,
        boundary_dispatch_attempt: row.try_get("boundary_dispatch_attempt")?,
        boundary_input_seq: row.try_get("boundary_input_seq")?,
        boundary_feed_seq: row.try_get("boundary_feed_seq")?,
        worker_cut_key: row.try_get("worker_cut_key")?,
        visible_prefix_input_count: row.try_get("visible_prefix_input_count")?,
        active_input_id: row.try_get("active_input_id")?,
        active_command_id: row.try_get("active_command_id")?,
        active_dispatch_attempt: row.try_get("active_dispatch_attempt")?,
        active_input_seq: row.try_get("active_input_seq")?,
        active_feed_seq: row.try_get("active_feed_seq")?,
        policy_model: row.try_get("policy_model")?,
        policy_effort: row.try_get("policy_effort")?,
        policy_permission_mode: row.try_get("policy_permission_mode")?,
        policy_instruction_profile: row.try_get("policy_instruction_profile")?,
        policy_instruction_revision: row.try_get("policy_instruction_revision")?,
        workdir_digest: row.try_get("workdir_digest")?,
        policy_digest: row.try_get("policy_digest")?,
        policy_settings_rev: row.try_get("policy_settings_rev")?,
        recipe_digest: row.try_get("recipe_digest")?,
    })
}

/// Привязка ребёнка, если есть. Чтение без замков: вызывающие, которым нужна
/// гонкоустойчивость, держат очередь ребёнка (её берёт и регистрация).
pub async fn binding_in_tx(
    conn: &mut PgConnection,
    child_conversation_id: Uuid,
) -> Result<Option<GuardedCopyBinding>, sqlx::Error> {
    let row = sqlx::query(
        "select child_conversation_id,purpose,owner_id,machine_id,source_conversation_id,harness,\
         expected_execution_id,expected_generation,accepting_execution_id,accepting_generation,\
         boundary_input_id,boundary_command_id,boundary_dispatch_attempt,boundary_input_seq,\
         boundary_feed_seq,worker_cut_key,visible_prefix_input_count,active_input_id,\
         active_command_id,active_dispatch_attempt,active_input_seq,active_feed_seq,policy_model,\
         policy_effort,policy_permission_mode,policy_instruction_profile,\
         policy_instruction_revision,workdir_digest,policy_digest,recipe_digest,policy_settings_rev \
         from guarded_copy_bindings where child_conversation_id=$1",
    )
    .bind(child_conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.as_ref().map(binding_from_row).transpose()
}

/// Есть ли защита у ребёнка. Дешёвая проверка для путей, которым строка привязки не нужна.
pub async fn is_guarded_in_tx(
    conn: &mut PgConnection,
    child_conversation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "select exists(select 1 from guarded_copy_bindings where child_conversation_id=$1)",
    )
    .bind(child_conversation_id)
    .fetch_one(&mut *conn)
    .await
}

/// Отказ обычному пути для защищённого ребёнка. Вызывающий обязан держать очередь
/// ребёнка: тогда регистрация не может вклиниться между проверкой и дальнейшими
/// записями, а проверка не видит полузаписанной чужой транзакции.
pub async fn refuse_if_guarded_in_tx(
    conn: &mut PgConnection,
    child_conversation_id: Uuid,
) -> Result<(), GuardedCopyError> {
    if is_guarded_in_tx(conn, child_conversation_id).await? {
        return Err(GuardedCopyError::Protected);
    }
    Ok(())
}

/// Канонический отпечаток по фиксированным строкам `ключ=значение`: порядок и домен
/// задаёт код, а не сериализация карты. Значения — только идентификаторы, счётчики,
/// короткие режимные строки политики и ключ воркера; содержимого вводов здесь нет.
fn digest_parts(parts: &[(&str, String)]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(RECIPE_DOMAIN.as_bytes());
    hasher.update(b"\n");
    for (key, value) in parts {
        hasher.update(key.as_bytes());
        hasher.update(b"=");
        hasher.update(value.as_bytes());
        hasher.update(b"\n");
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn policy_digest_of(
    model: &str,
    effort: &str,
    permission_mode: &str,
    instruction_profile: &str,
    instruction_revision: Option<i64>,
    harness: &str,
    settings_rev: i64,
) -> String {
    digest_parts(&[
        ("policy_version", "1".to_owned()),
        ("harness", harness.to_owned()),
        ("model", model.to_owned()),
        ("effort", effort.to_owned()),
        ("permission_mode", permission_mode.to_owned()),
        ("instruction_profile", instruction_profile.to_owned()),
        (
            "instruction_revision",
            instruction_revision.map_or_else(|| "-".to_owned(), |v| v.to_string()),
        ),
        // Ревизия настроек — монотонный счётчик применений политики, отдельная
        // величина от ревизии пресета: с ней откат значений к прежним рецепт
        // не воскрешает.
        ("settings_rev", settings_rev.to_string()),
    ])
}

fn recipe_digest_of(binding: &GuardedCopyBinding) -> String {
    let active = |value: Option<Uuid>| value.map_or_else(|| "-".to_owned(), |v| v.to_string());
    let active_num = |value: Option<i64>| value.map_or_else(|| "-".to_owned(), |v| v.to_string());
    digest_parts(&[
        ("purpose", format!("{:?}", binding.purpose)),
        ("owner_id", binding.owner_id.to_string()),
        ("machine_id", binding.machine_id.to_string()),
        (
            "source_conversation_id",
            binding.source_conversation_id.to_string(),
        ),
        ("harness", binding.harness.clone()),
        (
            "expected_execution_id",
            binding.expected_execution_id.to_string(),
        ),
        (
            "expected_generation",
            binding.expected_generation.to_string(),
        ),
        (
            "accepting_execution_id",
            binding.accepting_execution_id.to_string(),
        ),
        (
            "accepting_generation",
            binding.accepting_generation.to_string(),
        ),
        ("boundary_input_id", binding.boundary_input_id.to_string()),
        (
            "boundary_command_id",
            binding.boundary_command_id.to_string(),
        ),
        (
            "boundary_dispatch_attempt",
            binding.boundary_dispatch_attempt.to_string(),
        ),
        ("boundary_input_seq", binding.boundary_input_seq.to_string()),
        ("boundary_feed_seq", binding.boundary_feed_seq.to_string()),
        ("worker_cut_key", binding.worker_cut_key.clone()),
        (
            "visible_prefix_input_count",
            binding.visible_prefix_input_count.to_string(),
        ),
        ("active_input_id", active(binding.active_input_id)),
        ("active_command_id", active(binding.active_command_id)),
        (
            "active_dispatch_attempt",
            binding
                .active_dispatch_attempt
                .map_or_else(|| "-".to_owned(), |v| v.to_string()),
        ),
        ("active_input_seq", active_num(binding.active_input_seq)),
        ("active_feed_seq", active_num(binding.active_feed_seq)),
        (
            "child_conversation_id",
            binding.child_conversation_id.to_string(),
        ),
        ("workdir_digest", binding.workdir_digest.clone()),
        ("policy_digest", binding.policy_digest.clone()),
    ])
}

fn sha256_hex(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn request_from_selection(
    selection: &NativeSourceSelection,
) -> Result<NativeSourceRequest, GuardedCopyError> {
    Ok(match selection.purpose {
        NativeSourcePurposeKind::Branch => NativeSourceRequest::branch(
            selection.owner_id,
            selection.source_conversation_id,
            selection.expected_execution_id,
            selection.expected_generation,
            selection.boundary_input_id,
        ),
        NativeSourcePurposeKind::Side => {
            let active = selection.active.ok_or(GuardedCopyError::InvalidRequest)?;
            NativeSourceRequest::side(
                selection.owner_id,
                selection.source_conversation_id,
                selection.expected_execution_id,
                selection.expected_generation,
                active.input_id,
                active.dispatch_attempt,
            )
        }
    })
}

/// Регистрация внутри транзакции вызывающего.
///
/// Порядок замков повторяет общий порядок хаба: владелец, затем очередь ребёнка,
/// затем строка самого ребёнка. Без открытой транзакции вызывающего регистрация
/// запрещена: её замки обязаны держаться до конца записи одной транзакцией.
/// Очередь ребёнка держится до конца транзакции вызывающего, поэтому обычный старт,
/// ввод или выдача ребёнка не могут разойтись с регистрацией; выбор источника при
/// этом берёт свои замки внутри селектора. Дедлок на встречном порядке откатывает
/// транзакцию вызывающего целиком — это отказ, а не частичная привязка.
pub async fn register_in_tx(
    conn: &mut PgConnection,
    request: &RegisterGuardedCopy,
) -> Result<GuardedCopyBinding, GuardedCopyError> {
    // Замки регистрации держатся только внутри транзакции вызывающего: в автокоммите
    // каждый запрос фиксировался бы сам по себе, и проверка разошлась бы с записью.
    if !conn.is_in_transaction() {
        return Err(GuardedCopyError::InvalidRequest);
    }
    let selection = &request.selection;
    let child_id = request.child_conversation_id;
    if child_id == Uuid::nil()
        || selection.owner_id == Uuid::nil()
        || child_id == selection.source_conversation_id
    {
        return Err(GuardedCopyError::InvalidRequest);
    }
    // Пересчёт запроса до замков лишь строит форму; сам выбор делается ниже под замками.
    let source_request = request_from_selection(selection)?;
    crate::conversations::lock_owner(conn, selection.owner_id).await?;
    if crate::go_named::is_named_conversation_in_tx(&mut *conn, selection.source_conversation_id)
        .await?
    {
        return Err(GuardedCopyError::InvalidRequest);
    }
    let queued = sqlx::query_scalar::<_, Uuid>(
        "select conversation_id from queue_state where conversation_id=$1 for update",
    )
    .bind(child_id)
    .fetch_optional(&mut *conn)
    .await?
    .is_some();
    if !queued {
        return Err(GuardedCopyError::ChildNotFound);
    }
    // Строка ребёнка берётся сразу за его очередью, как в общем порядке хаба
    // (очередь, разговор): роль и политика ниже читаются уже под этим замком и
    // не могут измениться между проверкой и вставкой привязки.
    let child = sqlx::query(
        "select c.owner_id,c.machine_id,c.harness,c.side_of,c.side_kind,c.spawn_depth,\
         c.parent_conversation_id,c.trashed_at,c.workdir,c.model,c.effort,c.permission_mode,\
         c.instruction_profile,c.instruction_preset_revision,c.crunch_enabled,\
         c.pending_settings,c.settings_rev,m.role
           from conversations c join machines m on m.id=c.machine_id
          where c.id=$1 for update of c",
    )
    .bind(child_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(GuardedCopyError::ChildNotFound)?;
    // Выбор не принимается от вызывающего: те же идентификаторы заново проверяются
    // селектором под его замками в этой же транзакции.
    let fresh = select_native_source_in_tx(conn, &source_request).await?;
    if fresh != *selection {
        return Err(GuardedCopyError::SelectionMismatch);
    }
    let side_of: Option<Uuid> = child.try_get("side_of")?;
    let side_kind: String = child.try_get("side_kind")?;
    let permission_mode: String = child.try_get("permission_mode")?;
    let instruction_profile: String = child.try_get("instruction_profile")?;
    let instruction_revision: Option<i64> = child.try_get("instruction_preset_revision")?;
    let workdir: String = child.try_get("workdir")?;
    let pending: serde_json::Value = child.try_get("pending_settings")?;
    // Роль ребёнка обязана быть ровно создаваемой целью, а не похожей строкой:
    // делегат и сирота (глубина или родитель), копия отчёта и боковая копия вместо
    // ветки, а также незастывшая политика (ожидающие настройки) привязку не дают.
    // Канонический вид боковой копии повторяет `side::insert_copy_in_tx`.
    let purpose_ok = match selection.purpose {
        NativeSourcePurposeKind::Branch => side_of.is_none() && side_kind != "report",
        NativeSourcePurposeKind::Side => {
            side_of == Some(selection.source_conversation_id)
                && side_kind == "chat"
                && permission_mode == "read_only"
                && instruction_profile == "clean"
                && instruction_revision.is_none()
                && !child.try_get::<bool, _>("crunch_enabled")?
        }
    };
    let source_workdir: String =
        sqlx::query_scalar("select workdir from conversations where id=$1 and owner_id=$2")
            .bind(selection.source_conversation_id)
            .bind(selection.owner_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(GuardedCopyError::ChildMismatch)?;
    if child.try_get::<Uuid, _>("owner_id")? != selection.owner_id
        || child.try_get::<Uuid, _>("machine_id")? != selection.machine_id
        || child.try_get::<String, _>("harness")? != selection.harness
        || child
            .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("trashed_at")?
            .is_some()
        || child.try_get::<String, _>("role")? == crate::machines::ROLE_RUNNER
        || child.try_get::<i32, _>("spawn_depth")? != 0
        || child
            .try_get::<Option<Uuid>, _>("parent_conversation_id")?
            .is_some()
        || !pending
            .as_object()
            .is_some_and(|settings| settings.is_empty())
        || (selection.purpose == NativeSourcePurposeKind::Side && workdir != source_workdir)
        || !purpose_ok
    {
        return Err(GuardedCopyError::ChildMismatch);
    }
    let (active_input, active_command, active_attempt, active_seq, active_feed) =
        match &selection.active {
            Some(active) => (
                Some(active.input_id),
                Some(active.command_id),
                Some(active.dispatch_attempt),
                Some(active.input_seq),
                Some(active.feed_seq),
            ),
            None => (None, None, None, None, None),
        };
    let mut binding = GuardedCopyBinding {
        child_conversation_id: child_id,
        purpose: selection.purpose,
        owner_id: selection.owner_id,
        machine_id: selection.machine_id,
        source_conversation_id: selection.source_conversation_id,
        harness: selection.harness.clone(),
        expected_execution_id: selection.expected_execution_id,
        expected_generation: selection.expected_generation,
        accepting_execution_id: selection.accepting_execution_id,
        accepting_generation: selection.accepting_generation,
        boundary_input_id: selection.boundary_input_id,
        boundary_command_id: selection.boundary_command_id,
        boundary_dispatch_attempt: selection.boundary_dispatch_attempt,
        boundary_input_seq: selection.boundary_input_seq,
        boundary_feed_seq: selection.boundary_feed_seq,
        worker_cut_key: selection.token.clone(),
        visible_prefix_input_count: selection.visible_prefix_input_count,
        active_input_id: active_input,
        active_command_id: active_command,
        active_dispatch_attempt: active_attempt,
        active_input_seq: active_seq,
        active_feed_seq: active_feed,
        policy_model: child.try_get("model")?,
        policy_effort: child.try_get("effort")?,
        policy_permission_mode: permission_mode,
        policy_instruction_profile: instruction_profile,
        policy_instruction_revision: instruction_revision,
        workdir_digest: sha256_hex(&workdir),
        policy_digest: String::new(),
        policy_settings_rev: child.try_get("settings_rev")?,
        recipe_digest: String::new(),
    };
    binding.policy_digest = policy_digest_of(
        &binding.policy_model,
        &binding.policy_effort,
        &binding.policy_permission_mode,
        &binding.policy_instruction_profile,
        binding.policy_instruction_revision,
        &binding.harness,
        binding.policy_settings_rev,
    );
    binding.recipe_digest = recipe_digest_of(&binding);

    // Повтор той же идентичности идемпотентен; иная привязка того же ребёнка не правится.
    if let Some(existing) = binding_in_tx(conn, child_id).await? {
        if existing == binding {
            return Ok(existing);
        }
        return Err(GuardedCopyError::IncompatibleBinding);
    }
    // Ребёнок обязан быть пуст для обычного пути: ни исполнения, ни живого ввода,
    // ни незавершённой команды. Уже захваченная команда задним числом не отбирается.
    let legacy: bool = sqlx::query_scalar(
        "select exists(select 1 from executions where conversation_id=$1)
          or exists(select 1 from inputs where conversation_id=$1
                     and state not in ('cancelled','rejected'))
          or exists(select 1 from commands where conversation_id=$1
                     and delivery_state<>'completed')",
    )
    .bind(child_id)
    .fetch_one(&mut *conn)
    .await?;
    if legacy {
        return Err(GuardedCopyError::ClaimableLegacy);
    }
    sqlx::query(
        "insert into guarded_copy_bindings \
         (child_conversation_id,purpose,owner_id,machine_id,source_conversation_id,harness,\
          expected_execution_id,expected_generation,accepting_execution_id,accepting_generation,\
          boundary_input_id,boundary_command_id,boundary_dispatch_attempt,boundary_input_seq,\
          boundary_feed_seq,worker_cut_key,visible_prefix_input_count,active_input_id,\
          active_command_id,active_dispatch_attempt,active_input_seq,active_feed_seq,\
          policy_model,policy_effort,policy_permission_mode,policy_instruction_profile,\
          policy_instruction_revision,workdir_digest,policy_digest,recipe_digest,policy_settings_rev) \
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24,$25,$26,$27,$28,$29,$30,$31) \
         on conflict (child_conversation_id) do nothing",
    )
    .bind(binding.child_conversation_id)
    .bind(match binding.purpose {
        NativeSourcePurposeKind::Branch => "branch",
        NativeSourcePurposeKind::Side => "side",
    })
    .bind(binding.owner_id)
    .bind(binding.machine_id)
    .bind(binding.source_conversation_id)
    .bind(&binding.harness)
    .bind(binding.expected_execution_id)
    .bind(binding.expected_generation)
    .bind(binding.accepting_execution_id)
    .bind(binding.accepting_generation)
    .bind(binding.boundary_input_id)
    .bind(binding.boundary_command_id)
    .bind(binding.boundary_dispatch_attempt)
    .bind(binding.boundary_input_seq)
    .bind(binding.boundary_feed_seq)
    .bind(&binding.worker_cut_key)
    .bind(binding.visible_prefix_input_count)
    .bind(binding.active_input_id)
    .bind(binding.active_command_id)
    .bind(binding.active_dispatch_attempt)
    .bind(binding.active_input_seq)
    .bind(binding.active_feed_seq)
    .bind(&binding.policy_model)
    .bind(&binding.policy_effort)
    .bind(&binding.policy_permission_mode)
    .bind(&binding.policy_instruction_profile)
    .bind(binding.policy_instruction_revision)
    .bind(&binding.workdir_digest)
    .bind(&binding.policy_digest)
    .bind(&binding.recipe_digest)
    .bind(binding.policy_settings_rev)
    .execute(&mut *conn)
    .await?;
    // Строка перечитывается после вставки: гонка до вставки разрешается тем же
    // сравнением, а не молчаливой заменой.
    let stored = binding_in_tx(conn, child_id)
        .await?
        .ok_or(GuardedCopyError::Db(sqlx::Error::RowNotFound))?;
    if stored != binding {
        return Err(GuardedCopyError::IncompatibleBinding);
    }
    Ok(stored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_source::{NativeSourceRequest, select_native_source_in_tx, test_flow};
    use serde_json::json;
    use sqlx::PgPool;

    const NATIVE: &str = "native-session-synthetic";
    const TEXT: &str = "identical synthetic text";
    const CUT1: &str = "c2:1111111111111111111111111111111111111111111111111111111111111111";
    const CUT2: &str = "c2:2222222222222222222222222222222222222222222222222222222222222222";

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

    async fn new_child_for(
        pool: &PgPool,
        owner_id: Uuid,
        machine_id: Uuid,
        harness: &str,
        side_of: Option<Uuid>,
    ) -> Uuid {
        let child = crate::testkit::seed_conversation(pool, owner_id, machine_id).await;
        sqlx::query(
            "update conversations set harness=$2,model='synthetic-model',side_of=$3 where id=$1",
        )
        .bind(child)
        .bind(harness)
        .bind(side_of)
        .execute(pool)
        .await
        .unwrap();
        if side_of.is_some() {
            // Канонический вид боковой копии из `side::insert_copy_in_tx`.
            sqlx::query(
                "update conversations set side_kind='chat',permission_mode='read_only',\
                   instruction_profile='clean',instruction_preset_revision=null,\
                   crunch_enabled=false,spawn_depth=0,parent_conversation_id=null where id=$1",
            )
            .bind(child)
            .execute(pool)
            .await
            .unwrap();
        }
        child
    }

    async fn new_child(pool: &PgPool, history: &History, side_of: Option<Uuid>) -> Uuid {
        new_child_for(
            pool,
            history.seed.owner_id,
            history.seed.machine_id,
            "pi",
            side_of,
        )
        .await
    }

    async fn branch_selection(pool: &PgPool, history: &History) -> NativeSourceSelection {
        let mut conn = pool.acquire().await.unwrap();
        select_native_source_in_tx(
            &mut conn,
            &NativeSourceRequest::branch(
                history.seed.owner_id,
                history.seed.conversation_id,
                history.execution,
                1,
                history.m2,
            ),
        )
        .await
        .unwrap()
    }

    async fn register(
        pool: &PgPool,
        child: Uuid,
        selection: NativeSourceSelection,
    ) -> Result<GuardedCopyBinding, GuardedCopyError> {
        crate::db::in_tx(pool, move |conn| {
            Box::pin(async move {
                register_in_tx(
                    &mut *conn,
                    &RegisterGuardedCopy {
                        child_conversation_id: child,
                        selection,
                    },
                )
                .await
            })
        })
        .await
    }

    fn submit_request(owner: Uuid, child: Uuid, key: &str) -> crate::delivery::SubmitInput {
        crate::delivery::SubmitInput {
            owner_id: owner,
            conversation_id: child,
            idempotency_key: key.to_owned(),
            content: vec![crate::delivery::ContentBlock::Text {
                text: "synthetic guarded text".to_owned(),
            }],
            received_at: chrono::Utc::now(),
            correlation_id: Uuid::now_v7(),
            origin: None,
        }
    }

    #[tokio::test]
    async fn branch_binding_is_immutable_idempotent_and_blocks_ordinary_paths() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        let selection = branch_selection(&pool, &history).await;
        let child = new_child(&pool, &history, None).await;

        let binding = register(&pool, child, selection.clone()).await.unwrap();
        assert_eq!(binding.child_conversation_id, child);
        assert_eq!(binding.source_conversation_id, history.seed.conversation_id);
        assert_eq!(binding.boundary_input_id, history.m2);
        assert_eq!(binding.worker_cut_key, CUT2);
        assert_eq!(binding.policy_model, "synthetic-model");
        assert_eq!(binding.workdir_digest.len(), 64);
        assert_eq!(binding.policy_digest.len(), 64);
        assert_eq!(binding.recipe_digest.len(), 64);
        assert_ne!(binding.recipe_digest, CUT2[3..]);
        assert!(!format!("{binding:?}").contains(CUT2));
        let stored_key: String = sqlx::query_scalar(
            "select worker_cut_key from guarded_copy_bindings where child_conversation_id=$1",
        )
        .bind(child)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored_key, CUT2);

        // Та же идентичность — тот же результат; другая граница того же ребёнка — отказ.
        let again = register(&pool, child, selection.clone()).await.unwrap();
        assert_eq!(again, binding);
        // Ревизия настроек выросла (и значения ушли, и вернулись): рецепт прежней
        // политики не воскресает ни в изменённом, ни в возвращённом виде.
        sqlx::query(
            "update conversations set settings_rev=settings_rev+1,model='other-model' where id=$1",
        )
        .bind(child)
        .execute(&pool)
        .await
        .unwrap();
        assert!(matches!(
            register(&pool, child, selection.clone()).await,
            Err(GuardedCopyError::IncompatibleBinding)
        ));
        sqlx::query("update conversations set model='synthetic-model' where id=$1")
            .bind(child)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            register(&pool, child, selection.clone()).await,
            Err(GuardedCopyError::IncompatibleBinding)
        ));
        sqlx::query("update conversations set settings_rev=settings_rev-1 where id=$1")
            .bind(child)
            .execute(&pool)
            .await
            .unwrap();
        let mut forged = selection.clone();
        forged.visible_prefix_input_count += 1;
        assert!(matches!(
            register(&pool, child, forged).await,
            Err(GuardedCopyError::SelectionMismatch)
        ));
        // Строку нельзя переписать на месте.
        assert!(
            sqlx::query(
                "update guarded_copy_bindings set purpose='side' where child_conversation_id=$1"
            )
            .bind(child)
            .execute(&pool)
            .await
            .is_err()
        );

        // Обычный старт запрещён и не создаёт ни исполнения, ни команды.
        let started =
            crate::executions::start(&pool, history.seed.owner_id, child, Uuid::now_v7()).await;
        assert!(matches!(
            started,
            Err(crate::executions::ExecutionError::GuardedCopy)
        ));
        // Обычный ввод запрещён; сосед без защиты принимает ввод как раньше.
        let refused = crate::delivery::submit_input(
            &pool,
            submit_request(history.seed.owner_id, child, "guarded-input-1"),
        )
        .await;
        assert!(matches!(
            refused,
            Err(crate::delivery::SubmitError::GuardedCopy)
        ));
        let plain = new_child(&pool, &history, None).await;
        let accepted = crate::delivery::submit_input(
            &pool,
            submit_request(history.seed.owner_id, plain, "plain-input-1"),
        )
        .await;
        assert!(accepted.is_ok(), "{accepted:?}");

        // Выдача запрещена до всей остальной логики очереди.
        let dispatched = crate::delivery::dispatch::dispatch_next(
            &pool,
            child,
            crate::delivery::dispatch::GateInputs {
                machine_available: true,
                machine_reconciled: true,
                session_capabilities: vec!["pilot_v1".to_owned()],
            },
            Uuid::now_v7(),
        )
        .await
        .unwrap();
        assert_eq!(
            dispatched,
            crate::delivery::dispatch::DispatchOutcome::Blocked(vec![
                crate::delivery::dispatch::BlockReason::GuardedCopy
            ])
        );

        // Устаревшая команда после регистрации (прямая вставка в обход создания)
        // не захватывается и не переписывается в текстовый путь.
        let stale = Uuid::now_v7();
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state,dispatch_attempt) \
             values($1,$2,$3,'start_execution',$4,'pending',1)",
        )
        .bind(stale)
        .bind(history.seed.machine_id)
        .bind(child)
        .bind(json!({"harness":"pi","fork_recipe":{"harness":"pi","native_session_id":NATIVE,"cut":CUT2}}))
        .execute(&pool)
        .await
        .unwrap();
        let row = crate::outbox::CommandRow {
            id: stale,
            machine_id: history.seed.machine_id,
            conversation_id: Some(child),
            execution_id: None,
            execution_generation: None,
            kind: "start_execution".to_owned(),
            payload: json!({}),
            dispatch_attempt: 1,
        };
        let claimed = crate::outbox::claim_for_send(&pool, &row).await.unwrap();
        assert!(claimed.is_none());
        let (payload, claimed_at): (serde_json::Value, Option<chrono::DateTime<chrono::Utc>>) =
            sqlx::query_as("select payload,dispatch_claimed_at from commands where id=$1")
                .bind(stale)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(payload.get("fork_recipe").is_some());
        assert!(claimed_at.is_none());

        // Откат в текстовую ветку для защищённого ребёнка не происходит.
        sqlx::query(
            "insert into conversation_branches(conversation_id,id,source_conversation_id,source_input_id,source_title,input_id,base_source,excerpt,created_seq,created_at,start_path,fork_harness,fork_native_session_id,fork_cut) \
             values($1,$2,$3,$4,'synthetic',$4,'message','synthetic',1,now(),'native','pi',$5,$6)",
        )
        .bind(child)
        .bind(Uuid::now_v7())
        .bind(history.seed.conversation_id)
        .bind(history.m2)
        .bind(NATIVE)
        .bind(CUT2)
        .execute(&pool)
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let flipped =
            crate::branches::fallback_to_text_in_tx(&mut conn, child, Uuid::now_v7()).await;
        assert!(matches!(flipped, Ok(false)));
        let path: String = sqlx::query_scalar(
            "select start_path from conversation_branches where conversation_id=$1",
        )
        .bind(child)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(path, "native");
    }

    #[tokio::test]
    async fn side_binding_rejects_wrong_attempt_cross_owner_and_claimable_child() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        let (b_input, _b_command) = insert_turn(&pool, &history, 3, 30, 1, false, None).await;
        sqlx::query(
            "update conversation_derived set activity_state='working',activity_evidence='{\"kind\":\"working\",\"phase\":\"generating\"}' where conversation_id=$1",
        )
        .bind(history.seed.conversation_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "update queue_state set run_slot='running',run_slot_input_id=$2,run_slot_attempt=null,hold_reasons='[{\"reason\":\"run_in_progress\"}]' where conversation_id=$1",
        )
        .bind(history.seed.conversation_id)
        .bind(b_input)
        .execute(&pool)
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let selection = select_native_source_in_tx(
            &mut conn,
            &NativeSourceRequest::side(
                history.seed.owner_id,
                history.seed.conversation_id,
                history.execution,
                1,
                b_input,
                1,
            ),
        )
        .await
        .unwrap();
        drop(conn);
        let child = new_child(&pool, &history, Some(history.seed.conversation_id)).await;

        // Неверная попытка активного хода: пересчёт не сходится с заявленным.
        let mut wrong = selection.clone();
        wrong.active.as_mut().unwrap().dispatch_attempt = 2;
        assert!(matches!(
            register(&pool, child, wrong).await,
            Err(GuardedCopyError::Source(
                NativeSourceError::ActiveTurnMismatch
            ))
        ));
        // Чужой ребёнок: владелец не совпадает с владельцем выбора.
        let foreign_owner = Uuid::now_v7();
        sqlx::query("insert into owners(id) values($1)")
            .bind(foreign_owner)
            .execute(&pool)
            .await
            .unwrap();
        let foreign_machine = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'foreign')")
            .bind(foreign_machine)
            .bind(foreign_owner)
            .execute(&pool)
            .await
            .unwrap();
        let foreign_child =
            crate::testkit::seed_conversation(&pool, foreign_owner, foreign_machine).await;
        sqlx::query("update conversations set harness='pi' where id=$1")
            .bind(foreign_child)
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            register(&pool, foreign_child, selection.clone()).await,
            Err(GuardedCopyError::ChildMismatch)
        ));
        // Ребёнок с уже захваченной командой не становится защищённым задним числом.
        // У источника одна боковая копия (уникальность side_of), поэтому случай —
        // на отдельной истории ветки в той же базе.
        let history2 = seed_history(&pool).await;
        let branch2 = branch_selection(&pool, &history2).await;
        let legacy_child = new_child(&pool, &history2, None).await;
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state,dispatch_attempt) \
             values($1,$2,$3,'deliver_input','{}','pending',1)",
        )
        .bind(Uuid::now_v7())
        .bind(history2.seed.machine_id)
        .bind(legacy_child)
        .execute(&pool)
        .await
        .unwrap();
        assert!(matches!(
            register(&pool, legacy_child, branch2).await,
            Err(GuardedCopyError::ClaimableLegacy)
        ));
        let mut probe = pool.acquire().await.unwrap();
        assert!(
            binding_in_tx(&mut probe, legacy_child)
                .await
                .unwrap()
                .is_none()
        );
        drop(probe);

        // Чистый боковой ребёнок регистрируется, активный B сохраняется отдельно от ключа.
        let binding = register(&pool, child, selection).await.unwrap();
        assert_eq!(binding.purpose, NativeSourcePurposeKind::Side);
        assert_eq!(binding.active_input_id, Some(b_input));
        assert_eq!(binding.active_dispatch_attempt, Some(1));
        assert_eq!(binding.worker_cut_key, CUT2);
        assert_eq!(binding.boundary_input_id, history.m2);
    }

    #[tokio::test]
    async fn rollback_and_concurrent_registration_stay_atomic() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        let selection = branch_selection(&pool, &history).await;
        let child = new_child(&pool, &history, None).await;

        // Откат транзакции вызывающего не оставляет привязки.
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let _ = register_in_tx(
            &mut tx,
            &RegisterGuardedCopy {
                child_conversation_id: child,
                selection: selection.clone(),
            },
        )
        .await
        .unwrap();
        tx.rollback().await.unwrap();
        let mut probe = pool.acquire().await.unwrap();
        assert!(binding_in_tx(&mut probe, child).await.unwrap().is_none());
        drop(probe);

        // Вторая регистрация ждёт очередь первой и получает ту же привязку.
        let mut first = crate::db::begin(&pool).await.unwrap();
        let first_binding = register_in_tx(
            &mut first,
            &RegisterGuardedCopy {
                child_conversation_id: child,
                selection: selection.clone(),
            },
        )
        .await
        .unwrap();
        let pool2 = pool.clone();
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let started2 = started.clone();
        let child2 = child;
        let handle = tokio::spawn(async move {
            started2.notify_one();
            let mut tx = crate::db::begin(&pool2).await.unwrap();
            let result = register_in_tx(
                &mut tx,
                &RegisterGuardedCopy {
                    child_conversation_id: child2,
                    selection,
                },
            )
            .await;
            match result {
                Ok(binding) => {
                    tx.commit().await.unwrap();
                    Ok(binding)
                }
                Err(error) => {
                    let _ = tx.rollback().await;
                    Err(error)
                }
            }
        });
        started.notified().await;
        first.commit().await.unwrap();
        let second = handle.await.unwrap().unwrap();
        assert_eq!(second, first_binding);
    }

    async fn side_selection(pool: &PgPool, history: &History) -> NativeSourceSelection {
        let (b_input, _) = insert_turn(pool, history, 3, 30, 1, false, None).await;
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
        .bind(b_input)
        .execute(pool)
        .await
        .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        select_native_source_in_tx(
            &mut conn,
            &NativeSourceRequest::side(
                history.seed.owner_id,
                history.seed.conversation_id,
                history.execution,
                1,
                b_input,
                1,
            ),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn autocommit_and_unsuitable_children_are_refused() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        let selection = branch_selection(&pool, &history).await;
        let child = new_child(&pool, &history, None).await;

        // Без открытой транзакции регистрация запрещена до любых чтений и замков.
        let mut conn = pool.acquire().await.unwrap();
        let refused = register_in_tx(
            &mut conn,
            &RegisterGuardedCopy {
                child_conversation_id: child,
                selection: selection.clone(),
            },
        )
        .await;
        assert!(matches!(refused, Err(GuardedCopyError::InvalidRequest)));
        assert!(binding_in_tx(&mut conn, child).await.unwrap().is_none());
        drop(conn);

        // Делегат, сирота и незастывшая политика ветке не подходят.
        for sql in [
            "update conversations set spawn_depth=1 where id=$1",
            "update conversations set parent_conversation_id=$2 where id=$1",
            "update conversations set pending_settings='{\"model\":\"x\"}'::jsonb where id=$1",
        ] {
            let bad = new_child(&pool, &history, None).await;
            let mut query = sqlx::query(sql).bind(bad);
            if sql.contains("$2") {
                query = query.bind(history.seed.conversation_id);
            }
            query.execute(&pool).await.unwrap();
            assert!(
                matches!(
                    register(&pool, bad, selection.clone()).await,
                    Err(GuardedCopyError::ChildMismatch)
                ),
                "{sql}"
            );
        }

        // Боковой копии нужны ровно канонические вид, режим, изоляция и каталог.
        let sided = side_selection(&pool, &history).await;
        for sql in [
            "update conversations set side_kind='report' where id=$1",
            "update conversations set permission_mode='owner' where id=$1",
            "update conversations set instruction_profile='owner' where id=$1",
            "update conversations set workdir='/tmp/other' where id=$1",
        ] {
            let bad = new_child(&pool, &history, Some(history.seed.conversation_id)).await;
            sqlx::query(sqlx::AssertSqlSafe(sql.to_owned()))
                .bind(bad)
                .execute(&pool)
                .await
                .unwrap();
            assert!(
                matches!(
                    register(&pool, bad, sided.clone()).await,
                    Err(GuardedCopyError::ChildMismatch)
                ),
                "{sql}"
            );
            // У источника одна боковая копия: испорченную строку убираем до следующей.
            sqlx::query("delete from queue_state where conversation_id=$1")
                .bind(bad)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("delete from conversations where id=$1")
                .bind(bad)
                .execute(&pool)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn claim_uses_fresh_row_not_stale_snapshot() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        let selection = branch_selection(&pool, &history).await;
        let guarded = new_child(&pool, &history, None).await;
        register(&pool, guarded, selection).await.unwrap();
        let plain = new_child(&pool, &history, None).await;

        let guarded_cmd = Uuid::now_v7();
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state,dispatch_attempt) \
             values($1,$2,$3,'start_execution','{}','pending',1)",
        )
        .bind(guarded_cmd)
        .bind(history.seed.machine_id)
        .bind(guarded)
        .execute(&pool)
        .await
        .unwrap();
        // Устаревший снимок называет команду защитной и чужой разговор: захват
        // всё равно обязан смотреть в живую строку и отказать.
        let stale = crate::outbox::CommandRow {
            id: guarded_cmd,
            machine_id: history.seed.machine_id,
            conversation_id: Some(plain),
            execution_id: None,
            execution_generation: None,
            kind: "interrupt".to_owned(),
            payload: json!({}),
            dispatch_attempt: 1,
        };
        assert!(
            crate::outbox::claim_for_send(&pool, &stale)
                .await
                .unwrap()
                .is_none()
        );
        let claimed_at: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("select dispatch_claimed_at from commands where id=$1")
                .bind(guarded_cmd)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(claimed_at.is_none());

        // Тот же приём на незащищённом разговоре захватывает по живой строке,
        // и застрявшая защищённая команда не держит очередь остальных.
        let plain_cmd = Uuid::now_v7();
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state,dispatch_attempt) \
             values($1,$2,$3,'deliver_input',$4,'pending',1)",
        )
        .bind(plain_cmd)
        .bind(history.seed.machine_id)
        .bind(plain)
        .bind(json!({"conversation_id": plain, "content": []}))
        .execute(&pool)
        .await
        .unwrap();
        let stale_plain = crate::outbox::CommandRow {
            id: plain_cmd,
            machine_id: history.seed.machine_id,
            conversation_id: Some(guarded),
            execution_id: None,
            execution_generation: None,
            kind: "interrupt".to_owned(),
            payload: json!({}),
            dispatch_attempt: 1,
        };
        let claimed = crate::outbox::claim_for_send(&pool, &stale_plain)
            .await
            .unwrap();
        assert!(claimed.is_some());

        // Разговор в полезной нагрузке не совпадает со строкой: захват запрещён.
        let mismatched = Uuid::now_v7();
        sqlx::query(
            "insert into commands(id,machine_id,conversation_id,kind,payload,delivery_state,dispatch_attempt) \
             values($1,$2,$3,'deliver_input',$4,'pending',1)",
        )
        .bind(mismatched)
        .bind(history.seed.machine_id)
        .bind(plain)
        .bind(json!({"conversation_id": guarded, "content": []}))
        .execute(&pool)
        .await
        .unwrap();
        let row = crate::outbox::CommandRow {
            id: mismatched,
            machine_id: history.seed.machine_id,
            conversation_id: Some(plain),
            execution_id: None,
            execution_generation: None,
            kind: "deliver_input".to_owned(),
            payload: json!({}),
            dispatch_attempt: 1,
        };
        assert!(
            crate::outbox::claim_for_send(&pool, &row)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn claim_validates_execution_target_machine_and_generation() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        let selection = branch_selection(&pool, &history).await;
        let guarded = new_child(&pool, &history, None).await;
        register(&pool, guarded, selection).await.unwrap();
        let plain = new_child(&pool, &history, None).await;

        // Исполнения подставляются прямо в базу мимо регистрации: именно такие
        // строки и должна отсекать сверка, а не только живой путь создания.
        let guarded_exec = Uuid::now_v7();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state) values($1,$2,5,'created')",
        )
        .bind(guarded_exec)
        .bind(guarded)
        .execute(&pool)
        .await
        .unwrap();
        let plain_exec = Uuid::now_v7();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state) values($1,$2,3,'created')",
        )
        .bind(plain_exec)
        .bind(plain)
        .execute(&pool)
        .await
        .unwrap();
        let other_machine = Uuid::now_v7();
        sqlx::query("insert into machines(id,owner_id,name) values($1,$2,'other')")
            .bind(other_machine)
            .bind(history.seed.owner_id)
            .execute(&pool)
            .await
            .unwrap();

        #[allow(clippy::too_many_arguments)]
        async fn pending(
            pool: &PgPool,
            history: &History,
            conversation: Uuid,
            machine: Uuid,
            execution: Option<Uuid>,
            generation: Option<i64>,
            kind: &str,
            payload: serde_json::Value,
        ) -> Uuid {
            let id = Uuid::now_v7();
            sqlx::query(
                "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,delivery_state,dispatch_attempt) \
                 values($1,$2,$3,$4,$5,$6,$7,'pending',1)",
            )
            .bind(id)
            .bind(machine)
            .bind(conversation)
            .bind(execution)
            .bind(generation)
            .bind(kind)
            .bind(payload)
            .execute(pool)
            .await
            .unwrap();
            let _ = history;
            id
        }
        fn claim_row(
            id: Uuid,
            machine: Uuid,
            conversation: Uuid,
            attempt: i32,
        ) -> crate::outbox::CommandRow {
            crate::outbox::CommandRow {
                id,
                machine_id: machine,
                conversation_id: Some(conversation),
                execution_id: None,
                execution_generation: None,
                kind: "start_execution".to_owned(),
                payload: json!({}),
                dispatch_attempt: attempt,
            }
        }

        // Незащищённый разговор в строке не маскирует исполнение защищённого ребёнка.
        let masked = pending(
            &pool,
            &history,
            plain,
            history.seed.machine_id,
            Some(guarded_exec),
            Some(5),
            "start_execution",
            json!({}),
        )
        .await;
        assert!(
            crate::outbox::claim_for_send(
                &pool,
                &claim_row(masked, history.seed.machine_id, plain, 1),
            )
            .await
            .unwrap()
            .is_none()
        );

        // Контроль: своё исполнение, своя машина, своё поколение — захват проходит.
        let legit = pending(
            &pool,
            &history,
            plain,
            history.seed.machine_id,
            Some(plain_exec),
            Some(3),
            "start_execution",
            json!({}),
        )
        .await;
        assert!(
            crate::outbox::claim_for_send(
                &pool,
                &claim_row(legit, history.seed.machine_id, plain, 1),
            )
            .await
            .unwrap()
            .is_some()
        );

        // Чужая машина в строке: ушла бы не тому воркеру.
        let wrong_machine = pending(
            &pool,
            &history,
            plain,
            other_machine,
            Some(plain_exec),
            Some(3),
            "start_execution",
            json!({}),
        )
        .await;
        assert!(
            crate::outbox::claim_for_send(
                &pool,
                &claim_row(wrong_machine, history.seed.machine_id, plain, 1),
            )
            .await
            .unwrap()
            .is_none()
        );

        // Поколение в строке не совпало с поколением исполнения.
        let wrong_gen = pending(
            &pool,
            &history,
            plain,
            history.seed.machine_id,
            Some(plain_exec),
            Some(99),
            "start_execution",
            json!({}),
        )
        .await;
        assert!(
            crate::outbox::claim_for_send(
                &pool,
                &claim_row(wrong_gen, history.seed.machine_id, plain, 1),
            )
            .await
            .unwrap()
            .is_none()
        );

        // Попытка в снимке вызывающего не та: живой строки с ней нет.
        let attempt_cmd = pending(
            &pool,
            &history,
            plain,
            history.seed.machine_id,
            Some(plain_exec),
            Some(3),
            "start_execution",
            json!({}),
        )
        .await;
        assert!(
            crate::outbox::claim_for_send(
                &pool,
                &claim_row(attempt_cmd, history.seed.machine_id, plain, 2),
            )
            .await
            .unwrap()
            .is_none()
        );

        // Защитная команда по тому же исполнению защищённого ребёнка проходит.
        let stop = pending(
            &pool,
            &history,
            plain,
            history.seed.machine_id,
            Some(guarded_exec),
            Some(5),
            "interrupt",
            json!({}),
        )
        .await;
        assert!(
            crate::outbox::claim_for_send(
                &pool,
                &claim_row(stop, history.seed.machine_id, plain, 1)
            )
            .await
            .unwrap()
            .is_some()
        );

        // Присутствующий, но нечитаемый разговор в полезной нагрузке — не «отсутствует».
        let malformed = pending(
            &pool,
            &history,
            plain,
            history.seed.machine_id,
            None,
            None,
            "deliver_input",
            json!({"conversation_id": 123, "content": []}),
        )
        .await;
        assert!(
            crate::outbox::claim_for_send(
                &pool,
                &claim_row(malformed, history.seed.machine_id, plain, 1),
            )
            .await
            .unwrap()
            .is_none()
        );
    }

    #[tokio::test]
    async fn claim_rejects_inconsistent_conversation_and_execution_owners() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        // Два незащищённых разговора одной машины: ни один не отмечен защитой.
        let chat_a = new_child(&pool, &history, None).await;
        let chat_b = new_child(&pool, &history, None).await;
        let exec_b = Uuid::now_v7();
        sqlx::query(
            "insert into executions(id,conversation_id,generation,state) values($1,$2,3,'created')",
        )
        .bind(exec_b)
        .bind(chat_b)
        .execute(&pool)
        .await
        .unwrap();

        async fn pending_start(
            pool: &PgPool,
            history: &History,
            conversation: Option<Uuid>,
            execution: Uuid,
        ) -> Uuid {
            let id = Uuid::now_v7();
            sqlx::query(
                "insert into commands(id,machine_id,conversation_id,execution_id,execution_generation,kind,payload,delivery_state,dispatch_attempt) \
                 values($1,$2,$3,$4,3,'start_execution','{}','pending',1)",
            )
            .bind(id)
            .bind(history.seed.machine_id)
            .bind(conversation)
            .bind(execution)
            .execute(pool)
            .await
            .unwrap();
            id
        }
        fn accurate(
            id: Uuid,
            machine: Uuid,
            conversation: Option<Uuid>,
        ) -> crate::outbox::CommandRow {
            crate::outbox::CommandRow {
                id,
                machine_id: machine,
                conversation_id: conversation,
                execution_id: None,
                execution_generation: None,
                kind: "start_execution".to_owned(),
                payload: json!({}),
                dispatch_attempt: 1,
            }
        }

        // Разговор A в строке, исполнение разговора B: адресовать некому, захват
        // запрещён и метки на строке не остаётся.
        let mismatched = pending_start(&pool, &history, Some(chat_a), exec_b).await;
        assert!(
            crate::outbox::claim_for_send(
                &pool,
                &accurate(mismatched, history.seed.machine_id, Some(chat_a)),
            )
            .await
            .unwrap()
            .is_none()
        );
        let claimed_at: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("select dispatch_claimed_at from commands where id=$1")
                .bind(mismatched)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(claimed_at.is_none());

        // Тот же разговор в строке и в исполнении — обычный захват.
        let legit = pending_start(&pool, &history, Some(chat_b), exec_b).await;
        assert!(
            crate::outbox::claim_for_send(
                &pool,
                &accurate(legit, history.seed.machine_id, Some(chat_b)),
            )
            .await
            .unwrap()
            .is_some()
        );

        // Легальная устаревшая форма без разговора в строке команду не теряет:
        // владельца называет только исполнение, и оно согласовано.
        let nullable = pending_start(&pool, &history, None, exec_b).await;
        assert!(
            crate::outbox::claim_for_send(
                &pool,
                &accurate(nullable, history.seed.machine_id, None)
            )
            .await
            .unwrap()
            .is_some()
        );
    }

    #[tokio::test]
    async fn migration_checks_reject_bad_binding_shapes() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        #[allow(clippy::too_many_arguments)]
        async fn raw_insert(
            pool: &PgPool,
            history: &History,
            child: Uuid,
            purpose: &str,
            key: &str,
            active_attempt: Option<i32>,
            policy_digest: &str,
            workdir_digest: &str,
            boundary_seq: i64,
            visible: i64,
        ) -> Result<(), sqlx::Error> {
            let active = purpose == "side";
            sqlx::query(
                "insert into guarded_copy_bindings(child_conversation_id,purpose,owner_id,machine_id,\
                   source_conversation_id,harness,expected_execution_id,expected_generation,\
                   accepting_execution_id,accepting_generation,boundary_input_id,boundary_command_id,\
                   boundary_dispatch_attempt,boundary_input_seq,boundary_feed_seq,worker_cut_key,\
                   visible_prefix_input_count,active_input_id,active_command_id,active_dispatch_attempt,\
                   active_input_seq,active_feed_seq,policy_model,policy_effort,policy_permission_mode,\
                   policy_instruction_profile,workdir_digest,policy_digest,recipe_digest,policy_settings_rev) \
                 values($1,$2,$3,$4,$5,'pi',$6,1,$6,1,$7,$8,1,$9,10,$10,$11, \
                   case when $16 then $7 else null end, case when $16 then $8 else null end, $12, \
                   case when $16 then 2 else null end, case when $16 then 20 else null end, \
                   'm','e','owner','owner',$13,$14,$15,0)",
            )
            .bind(child)
            .bind(purpose)
            .bind(history.seed.owner_id)
            .bind(history.seed.machine_id)
            .bind(history.seed.conversation_id)
            .bind(history.execution)
            .bind(Uuid::now_v7())
            .bind(Uuid::now_v7())
            .bind(boundary_seq)
            .bind(key)
            .bind(visible)
            .bind(active_attempt)
            .bind(workdir_digest)
            .bind(policy_digest)
            .bind("a".repeat(64))
            .bind(active)
            .execute(pool)
            .await?;
            Ok(())
        }
        let hex64 = "a".repeat(64);
        let good_key = format!("c2:{}", "1".repeat(64));
        // Исправная строка проходит; каждая испорченная форма отклоняется базой.
        let ok_child = new_child(&pool, &history, None).await;
        raw_insert(
            &pool, &history, ok_child, "branch", &good_key, None, &hex64, &hex64, 1, 1,
        )
        .await
        .unwrap();
        let upper_key = format!("c2:{}", "A".repeat(64));
        let zero_key = format!("c2:{}", "0".repeat(64));
        let cases = vec![
            // purpose, active_attempt, key, policy, workdir, boundary_seq, visible
            (
                "side",
                None,
                good_key.as_str(),
                hex64.as_str(),
                hex64.as_str(),
                1,
                1,
            ),
            (
                "branch",
                None,
                upper_key.as_str(),
                hex64.as_str(),
                hex64.as_str(),
                1,
                1,
            ),
            (
                "branch",
                None,
                zero_key.as_str(),
                hex64.as_str(),
                hex64.as_str(),
                1,
                1,
            ),
            (
                "branch",
                None,
                "c2:short",
                hex64.as_str(),
                hex64.as_str(),
                1,
                1,
            ),
            ("branch", None, good_key.as_str(), "Z", hex64.as_str(), 1, 1),
            (
                "branch",
                None,
                good_key.as_str(),
                hex64.as_str(),
                "short",
                1,
                1,
            ),
            (
                "branch",
                None,
                good_key.as_str(),
                hex64.as_str(),
                hex64.as_str(),
                0,
                1,
            ),
            (
                "branch",
                None,
                good_key.as_str(),
                hex64.as_str(),
                hex64.as_str(),
                1,
                0,
            ),
        ];
        for (purpose, attempt, key, policy, workdir, seq, visible) in cases {
            let bad = new_child(&pool, &history, None).await;
            let result = raw_insert(
                &pool, &history, bad, purpose, key, attempt, policy, workdir, seq, visible,
            )
            .await;
            assert!(result.is_err(), "{purpose} {key}");
        }
    }

    #[tokio::test]
    async fn lost_source_does_not_remove_protection_and_child_purges() {
        let pool = crate::testkit::db().await;
        let history = seed_history(&pool).await;
        let selection = branch_selection(&pool, &history).await;
        let child = new_child(&pool, &history, None).await;
        register(&pool, child, selection).await.unwrap();

        // Источник потерян и выбор больше не собирается, защита ребёнка остаётся:
        // строка привязки не зависит от источника.
        sqlx::query("update executions set state='owner_lost' where id=$1")
            .bind(history.execution)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("update conversations set trashed_at=now() where id=$1")
            .bind(history.seed.conversation_id)
            .execute(&pool)
            .await
            .unwrap();
        let started =
            crate::executions::start(&pool, history.seed.owner_id, child, Uuid::now_v7()).await;
        assert!(matches!(
            started,
            Err(crate::executions::ExecutionError::GuardedCopy)
        ));

        // Очистка ребёнка удаляет привязку своим же порядком строк и не встаёт на ней.
        sqlx::query("delete from guarded_copy_bindings where child_conversation_id=$1")
            .bind(child)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("delete from queue_state where conversation_id=$1")
            .bind(child)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("delete from conversations where id=$1")
            .bind(child)
            .execute(&pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn real_opencode_side_selection_and_guarded_binding_use_actual_transactions() {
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
        let b_finished: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("select finished_at from runs where input_command_id=$1")
                .bind(b.command_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(b_finished, None);

        let mut tx = crate::db::begin(&pool).await.unwrap();
        let selection = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&flow, b.input_id, b.attempt),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let child = new_child_for(
            &pool,
            flow.seed.owner_id,
            flow.seed.machine_id,
            "opencode",
            Some(flow.seed.conversation_id),
        )
        .await;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let binding = register_in_tx(
            &mut tx,
            &RegisterGuardedCopy {
                child_conversation_id: child,
                selection,
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(binding.purpose, NativeSourcePurposeKind::Side);
        assert_eq!(binding.harness, "opencode");
        assert_eq!(binding.boundary_input_id, a.input_id);
        assert_eq!(binding.boundary_command_id, a.command_id);
        assert_eq!(binding.boundary_dispatch_attempt, a.attempt);
        assert_eq!(binding.visible_prefix_input_count, 1);
        assert_eq!(binding.worker_cut_key, CUT1);
        assert_eq!(binding.active_input_id, Some(b.input_id));
        assert_eq!(binding.active_command_id, Some(b.command_id));
        assert_eq!(binding.active_dispatch_attempt, Some(b.attempt));
    }

    #[tokio::test]
    async fn side_binding_uses_positive_attempt_above_one_and_rejects_stale() {
        let pool = crate::testkit::db().await;
        let flow = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &flow, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &flow, TEXT, true).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        assert_eq!(b.attempt, 2);
        let (slot, slot_input, slot_attempt) =
            test_flow::slot_columns(&pool, flow.seed.conversation_id).await;
        assert_eq!(slot, "running");
        assert_eq!(slot_input, Some(b.input_id));
        assert_eq!(slot_attempt, None);

        let mut tx = crate::db::begin(&pool).await.unwrap();
        let selection = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&flow, b.input_id, b.attempt),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(selection.active.unwrap().dispatch_attempt, 2);

        let child = new_child_for(
            &pool,
            flow.seed.owner_id,
            flow.seed.machine_id,
            "opencode",
            Some(flow.seed.conversation_id),
        )
        .await;
        let mut stale = selection.clone();
        stale.active.as_mut().unwrap().dispatch_attempt = 1;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let rejected = register_in_tx(
            &mut tx,
            &RegisterGuardedCopy {
                child_conversation_id: child,
                selection: stale,
            },
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(
            rejected,
            Err(GuardedCopyError::Source(
                NativeSourceError::ActiveTurnMismatch
            ))
        ));
        let mut probe = pool.acquire().await.unwrap();
        assert!(binding_in_tx(&mut probe, child).await.unwrap().is_none());
        drop(probe);

        let mut tx = crate::db::begin(&pool).await.unwrap();
        let binding = register_in_tx(
            &mut tx,
            &RegisterGuardedCopy {
                child_conversation_id: child,
                selection,
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(binding.active_dispatch_attempt, Some(2));
        assert_eq!(binding.active_input_id, Some(b.input_id));
        assert_eq!(binding.active_command_id, Some(b.command_id));
    }

    #[tokio::test]
    async fn side_registration_rejects_changed_b_or_c_between_selection_and_registration() {
        let pool = crate::testkit::db().await;
        let flow = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &flow, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &flow, TEXT, false).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let selection = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&flow, b.input_id, b.attempt),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let child = new_child_for(
            &pool,
            flow.seed.owner_id,
            flow.seed.machine_id,
            "opencode",
            Some(flow.seed.conversation_id),
        )
        .await;

        test_flow::finish_active_turn(&pool, &flow, &b, None).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let finished = register_in_tx(
            &mut tx,
            &RegisterGuardedCopy {
                child_conversation_id: child,
                selection: selection.clone(),
            },
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(
            finished,
            Err(GuardedCopyError::Source(NativeSourceError::SideNotActive))
        ));
        let mut probe = pool.acquire().await.unwrap();
        assert!(binding_in_tx(&mut probe, child).await.unwrap().is_none());
        drop(probe);

        let _c = test_flow::dispatch_accept_start_active(&pool, &flow, "next turn", false).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let moved = register_in_tx(
            &mut tx,
            &RegisterGuardedCopy {
                child_conversation_id: child,
                selection,
            },
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(
            moved,
            Err(GuardedCopyError::Source(
                NativeSourceError::ActiveTurnMismatch
            ))
        ));
        let mut probe = pool.acquire().await.unwrap();
        assert!(binding_in_tx(&mut probe, child).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn side_registration_rejects_pause_and_competing_work_after_selection() {
        let pool = crate::testkit::db().await;

        let paused = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &paused, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, paused.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &paused, TEXT, false).await;
        test_flow::refresh_activity(&pool, paused.seed.conversation_id).await;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let selection = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&paused, b.input_id, b.attempt),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let child = new_child_for(
            &pool,
            paused.seed.owner_id,
            paused.seed.machine_id,
            "opencode",
            Some(paused.seed.conversation_id),
        )
        .await;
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
        let blocked = register_in_tx(
            &mut tx,
            &RegisterGuardedCopy {
                child_conversation_id: child,
                selection,
            },
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(
            blocked,
            Err(GuardedCopyError::Source(
                NativeSourceError::PausedOrHeldWork
            ))
        ));
        let mut probe = pool.acquire().await.unwrap();
        assert!(binding_in_tx(&mut probe, child).await.unwrap().is_none());
        drop(probe);

        let competing = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &competing, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, competing.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &competing, TEXT, false).await;
        test_flow::refresh_activity(&pool, competing.seed.conversation_id).await;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let selection = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&competing, b.input_id, b.attempt),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let child = new_child_for(
            &pool,
            competing.seed.owner_id,
            competing.seed.machine_id,
            "opencode",
            Some(competing.seed.conversation_id),
        )
        .await;
        let _queued = test_flow::submit_input(&pool, &competing, "competing").await;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let blocked = register_in_tx(
            &mut tx,
            &RegisterGuardedCopy {
                child_conversation_id: child,
                selection,
            },
        )
        .await;
        tx.rollback().await.unwrap();
        assert!(matches!(
            blocked,
            Err(GuardedCopyError::Source(NativeSourceError::LaterTurnExists))
        ));
        let mut probe = pool.acquire().await.unwrap();
        assert!(binding_in_tx(&mut probe, child).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn concurrent_side_registration_with_real_flow_stays_atomic() {
        let pool = crate::testkit::db().await;
        let flow = test_flow::start_opencode_execution(&pool, NATIVE).await;
        let _a = test_flow::settle_completed_turn(&pool, &flow, TEXT, CUT1).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        let b = test_flow::dispatch_accept_start_active(&pool, &flow, TEXT, false).await;
        test_flow::refresh_activity(&pool, flow.seed.conversation_id).await;
        let mut tx = crate::db::begin(&pool).await.unwrap();
        let selection = select_native_source_in_tx(
            &mut tx,
            &test_flow::side_request(&flow, b.input_id, b.attempt),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let child = new_child_for(
            &pool,
            flow.seed.owner_id,
            flow.seed.machine_id,
            "opencode",
            Some(flow.seed.conversation_id),
        )
        .await;

        let mut first = crate::db::begin(&pool).await.unwrap();
        let first_binding = register_in_tx(
            &mut first,
            &RegisterGuardedCopy {
                child_conversation_id: child,
                selection: selection.clone(),
            },
        )
        .await
        .unwrap();
        let pool2 = pool.clone();
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let started2 = started.clone();
        let handle = tokio::spawn(async move {
            started2.notify_one();
            let mut tx = crate::db::begin(&pool2).await.unwrap();
            let result = register_in_tx(
                &mut tx,
                &RegisterGuardedCopy {
                    child_conversation_id: child,
                    selection,
                },
            )
            .await;
            match result {
                Ok(binding) => {
                    tx.commit().await.unwrap();
                    Ok(binding)
                }
                Err(error) => {
                    let _ = tx.rollback().await;
                    Err(error)
                }
            }
        });
        started.notified().await;
        first.commit().await.unwrap();
        let second = handle.await.unwrap().unwrap();
        assert_eq!(second, first_binding);
        assert_eq!(second.active_dispatch_attempt, Some(b.attempt));
    }
}
