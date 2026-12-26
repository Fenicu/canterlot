//! Учёт реально назначенных ходов именованной пары Go. Пока нет привязки
//! исполнения 0201/#446, единственный источник фактов нагрузки — явная
//! регистрация стабильного идентификатора хода с неизменяемой парой и
//! тарификацией. Строки legacy-трафика сюда не синтезируются.
//!
//! Все функции работают в транзакции вызывающего. Обработчик журнала захватывает
//! пары и состояние опроса до очереди и назначения. Удаление под очередью
//! не захватывает исторические пары.

mod purged;

pub(crate) use purged::archive_purged_workload_in_tx;

use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::go_usage;
use crate::quota_identity::QuotaPair;
use crate::quota_lifecycle::source_pair_evidence::{AssignmentSource, assignment_evidence_in_tx};
use crate::quota_lifecycle::{self, GO_SUBSCRIPTION};

#[derive(Debug, thiserror::Error)]
pub enum TurnAssignmentError {
    #[error("turn assignment conflict")]
    Conflict,
    #[error("invalid turn assignment: {0}")]
    Invalid(&'static str),
    #[error("turn pair is not a named OpenCode Go pair")]
    NotNamed,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnBilling {
    Paid,
    Free,
}

impl TurnBilling {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Paid => "paid",
            Self::Free => "free",
        }
    }

    fn parse(value: &str) -> Result<Self, TurnAssignmentError> {
        match value {
            "paid" => Ok(Self::Paid),
            "free" => Ok(Self::Free),
            _ => Err(TurnAssignmentError::Invalid("unknown turn billing")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnState {
    Assigned,
    Active,
    Uncertain,
    Completed,
    Cancelled,
}

impl TurnState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Assigned => "assigned",
            Self::Active => "active",
            Self::Uncertain => "uncertain",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }

    fn parse(value: &str) -> Result<Self, TurnAssignmentError> {
        match value {
            "assigned" => Ok(Self::Assigned),
            "active" => Ok(Self::Active),
            "uncertain" => Ok(Self::Uncertain),
            "completed" => Ok(Self::Completed),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(TurnAssignmentError::Invalid("unknown turn state")),
        }
    }
}

#[derive(sqlx::FromRow)]
struct TurnRow {
    turn_id: Uuid,
    owner_id: Uuid,
    conversation_id: Uuid,
    harness: String,
    subscription: String,
    account: String,
    billing: String,
    state: String,
    completion_seq: Option<i64>,
    completion_machine_id: Option<Uuid>,
    completion_profile_id: Option<Uuid>,
    completion_activation_epoch: Option<Uuid>,
    completion_restore_generation: Option<Uuid>,
    confirmed_source_pin_id: Option<i64>,
    through_pin_id: Option<i64>,
    registered_at: DateTime<Utc>,
    transmission_started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
    cancelled_at: Option<DateTime<Utc>>,
    updated_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnAssignment {
    pub turn_id: Uuid,
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub harness: String,
    pub pair: QuotaPair,
    pub billing: TurnBilling,
    pub state: TurnState,
    pub completion_seq: Option<u64>,
    pub registered_at: DateTime<Utc>,
    pub transmission_started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub cancelled_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

impl TurnRow {
    fn into_assignment(self) -> Result<TurnAssignment, TurnAssignmentError> {
        let pair = QuotaPair::new(self.subscription, self.account)
            .map_err(|_| TurnAssignmentError::Invalid("invalid turn pair"))?;
        Ok(TurnAssignment {
            turn_id: self.turn_id,
            owner_id: self.owner_id,
            conversation_id: self.conversation_id,
            harness: self.harness,
            pair,
            billing: TurnBilling::parse(&self.billing)?,
            state: TurnState::parse(&self.state)?,
            completion_seq: self
                .completion_seq
                .map(|value| {
                    u64::try_from(value)
                        .map_err(|_| TurnAssignmentError::Invalid("invalid completion sequence"))
                })
                .transpose()?,
            registered_at: self.registered_at,
            transmission_started_at: self.transmission_started_at,
            completed_at: self.completed_at,
            cancelled_at: self.cancelled_at,
            updated_at: self.updated_at,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnRegistration {
    pub turn_id: Uuid,
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub harness: String,
    pub pair: QuotaPair,
    pub billing: TurnBilling,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnRegistrationOutcome {
    Created(TurnAssignment),
    Replayed(TurnAssignment),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnTransition {
    Changed(TurnAssignment),
    Unchanged(TurnAssignment),
}

impl TurnTransition {
    pub fn assignment(&self) -> &TurnAssignment {
        match self {
            Self::Changed(assignment) | Self::Unchanged(assignment) => assignment,
        }
    }

    pub fn changed(&self) -> bool {
        matches!(self, Self::Changed(_))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnCompletion {
    NoAssignment,
    Completed {
        assignment: TurnAssignment,
        completion_seq: Option<u64>,
        advanced_completion: bool,
        pending_refresh: bool,
    },
    Replayed {
        assignment: TurnAssignment,
    },
    Cancelled {
        assignment: TurnAssignment,
    },
}

impl TurnCompletion {
    pub fn advanced_completion(&self) -> bool {
        matches!(
            self,
            Self::Completed {
                advanced_completion: true,
                ..
            }
        )
    }

    pub fn pending_refresh(&self) -> bool {
        matches!(
            self,
            Self::Completed {
                pending_refresh: true,
                ..
            }
        )
    }
}

/// Минимальная неизменяемая привязка хода для предварительного захвата пар.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnBinding {
    pub owner_id: Uuid,
    pub conversation_id: Uuid,
    pub harness: String,
    pub pair: QuotaPair,
    pub billing: TurnBilling,
}

/// Счётчики ходов пары: различные устойчивые идентификаторы ходов суммируются
/// по всем харнессам, повтор регистрации не даёт второго хода.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnWorkload {
    pub active_paid: u64,
    pub awaiting_reflection_paid: u64,
    pub free: u64,
    pub uncertain_paid: u64,
}

impl TurnWorkload {
    pub fn unobserved_paid(self) -> u64 {
        self.active_paid
            .saturating_add(self.awaiting_reflection_paid)
    }
}

async fn row_for_update_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    turn_id: Uuid,
) -> Result<Option<TurnRow>, TurnAssignmentError> {
    Ok(sqlx::query_as::<_, TurnRow>(
        "select * from quota_turn_assignments
          where turn_id=$1 and owner_id=$2 for update",
    )
    .bind(turn_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?)
}

async fn require_row_for_update_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    turn_id: Uuid,
) -> Result<TurnRow, TurnAssignmentError> {
    row_for_update_in_tx(&mut *conn, owner_id, turn_id)
        .await?
        .ok_or(TurnAssignmentError::Invalid("turn assignment not found"))
}

/// Прочитать назначение без замка (для предварительного прохода и показа).
pub async fn turn_assignment_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    turn_id: Uuid,
) -> Result<Option<TurnAssignment>, TurnAssignmentError> {
    let row = sqlx::query_as::<_, TurnRow>(
        "select * from quota_turn_assignments where turn_id=$1 and owner_id=$2",
    )
    .bind(turn_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(TurnRow::into_assignment).transpose()
}

/// Неизменяемая привязка хода по устойчивому идентификатору; владелец
/// проверяется вызывающим по найденной строке.
pub async fn turn_binding_in_tx(
    conn: &mut PgConnection,
    turn_id: Uuid,
) -> Result<Option<TurnBinding>, sqlx::Error> {
    let row: Option<(Uuid, Uuid, String, String, String, String)> = sqlx::query_as(
        "select owner_id, conversation_id, harness, subscription, account, billing
           from quota_turn_assignments where turn_id=$1",
    )
    .bind(turn_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((owner_id, conversation_id, harness, subscription, account, billing)) = row else {
        return Ok(None);
    };
    let pair = QuotaPair::new(subscription, account)
        .map_err(|_| sqlx::Error::Protocol("invalid turn pair".into()))?;
    let billing = TurnBilling::parse(&billing)
        .map_err(|_| sqlx::Error::Protocol("invalid turn billing".into()))?;
    Ok(Some(TurnBinding {
        owner_id,
        conversation_id,
        harness,
        pair,
        billing,
    }))
}

/// Итог поиска доверенной привязки хода по устойчивому идентификатору команды.
/// Отсутствие строки — прежний путь; несовпадение формы или содержимого —
/// устаревший/чужой факт, который не должен ни маршрутизироваться, ни падать
/// в старый владельческий канал.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TurnAuthorityLookup {
    Absent,
    Invalid,
    Valid(Box<TurnAuthority>),
}

/// Доверенная привязка хода, проверенная по команде, разговору, машине и
/// исполнению. Модель берётся из неизменяемого назначения выдачи, если оно
/// однозначно; `None` значит, что модель этим путём не доказана.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TurnAuthority {
    pub binding: TurnBinding,
    pub conversation_id: Uuid,
    pub execution_id: Uuid,
    pub execution_generation: i64,
    pub conversation_harness: String,
    pub model: Option<String>,
    pub legacy_binding: Option<crate::quota_identity::BindingIdentity>,
}

/// Найти и проверить устойчивую привязку хода по команде и фактическому
/// исполнению машины. Никакие старые эвристики меток и разрешения снимка здесь
/// не участвуют: только назначение хода, команда, разговор и исполнение.
pub(crate) async fn authoritative_turn_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    turn_id: Uuid,
) -> Result<TurnAuthorityLookup, sqlx::Error> {
    if owner_id.is_nil() || machine_id.is_nil() || turn_id.is_nil() {
        return Ok(TurnAuthorityLookup::Invalid);
    }
    let binding = match turn_binding_in_tx(&mut *conn, turn_id).await? {
        Some(binding) => binding,
        None => return Ok(TurnAuthorityLookup::Absent),
    };
    type TurnCommandRow = (
        String,
        Uuid,
        Uuid,
        Option<Uuid>,
        Option<i64>,
        Uuid,
        Uuid,
        String,
        Option<i64>,
        Option<Uuid>,
    );
    let row: Option<TurnCommandRow> = sqlx::query_as(
        "select c.kind, c.machine_id, c.conversation_id, c.execution_id,
                c.execution_generation, conv.owner_id, conv.machine_id, conv.harness,
                e.generation, e.conversation_id
           from commands c
           join conversations conv on conv.id=c.conversation_id
           left join executions e on e.id=c.execution_id
          where c.id=$1",
    )
    .bind(turn_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((
        kind,
        command_machine,
        command_conversation,
        command_execution,
        command_generation,
        conv_owner,
        conv_machine,
        conv_harness,
        execution_generation,
        execution_conversation,
    )) = row
    else {
        return Ok(TurnAuthorityLookup::Invalid);
    };
    if binding.owner_id != owner_id
        || binding.conversation_id != command_conversation
        || kind != "go_input"
        || command_machine != machine_id
        || conv_owner != owner_id
        || conv_machine != machine_id
        || conv_harness != binding.harness
        || binding.pair.subscription != GO_SUBSCRIPTION
    {
        return Ok(TurnAuthorityLookup::Invalid);
    }
    let Some(execution_id) = command_execution else {
        return Ok(TurnAuthorityLookup::Invalid);
    };
    let Some(generation) = execution_generation else {
        return Ok(TurnAuthorityLookup::Invalid);
    };
    if generation <= 0
        || command_generation != Some(generation)
        || execution_conversation != Some(command_conversation)
    {
        return Ok(TurnAuthorityLookup::Invalid);
    }
    if !quota_lifecycle::is_named_pair_in_tx(
        &mut *conn,
        owner_id,
        &binding.pair.subscription,
        &binding.pair.account,
    )
    .await?
    {
        return Ok(TurnAuthorityLookup::Invalid);
    }
    let Some(command_binding) = crate::go_named::command_binding_in_tx(&mut *conn, turn_id).await?
    else {
        return Ok(TurnAuthorityLookup::Invalid);
    };
    if command_binding.command_id != turn_id
        || command_binding.kind != "go_input"
        || command_binding.conversation_id != binding.conversation_id
        || command_binding.machine_id != machine_id
        || command_binding.harness != binding.harness
        || command_binding.account != binding.pair.account
        || command_binding.execution_id != Some(execution_id)
        || command_binding.execution_generation != Some(generation)
        || command_binding.model.is_empty()
    {
        return Ok(TurnAuthorityLookup::Invalid);
    }
    let pricing_matches = matches!(
        (command_binding.pricing.as_str(), binding.billing),
        ("paid", TurnBilling::Paid) | ("free", TurnBilling::Free)
    );
    if !pricing_matches {
        return Ok(TurnAuthorityLookup::Invalid);
    }
    let Some(execution_binding) =
        crate::go_named::execution_binding_in_tx(&mut *conn, execution_id).await?
    else {
        return Ok(TurnAuthorityLookup::Invalid);
    };
    // Модель, цена и поколение каталога в строке исполнения описывают его старт.
    // Более поздняя команда того же профиля может законно сменить модель или
    // тариф, не заменяя исполнение: сверяем её собственные точные факты с
    // назначением хода выше, а здесь требуем лишь неизменяемую идентичность.
    if execution_binding.execution_id != execution_id
        || execution_binding.conversation_id != command_binding.conversation_id
        || execution_binding.execution_generation != generation
        || execution_binding.machine_id != command_binding.machine_id
        || execution_binding.harness != command_binding.harness
        || execution_binding.account != command_binding.account
        || execution_binding.profile_id != command_binding.profile_id
        || execution_binding.binding_revision != command_binding.binding_revision
    {
        return Ok(TurnAuthorityLookup::Invalid);
    }
    let Some(chat_binding) =
        crate::go_named::chat_binding_in_tx(&mut *conn, command_binding.conversation_id).await?
    else {
        return Ok(TurnAuthorityLookup::Invalid);
    };
    if chat_binding.owner_id != owner_id
        || chat_binding.machine_id != command_binding.machine_id
        || chat_binding.harness != command_binding.harness
        || chat_binding.account != command_binding.account
        || chat_binding.profile_id != command_binding.profile_id
    {
        return Ok(TurnAuthorityLookup::Invalid);
    }
    Ok(TurnAuthorityLookup::Valid(Box::new(TurnAuthority {
        binding,
        conversation_id: command_conversation,
        execution_id,
        execution_generation: generation,
        conversation_harness: conv_harness,
        model: Some(command_binding.model),
        legacy_binding: None,
    })))
}

/// Разговор с именованной привязкой хода: старые журнальные показания такого
/// харнесса больше не считаются авторитетным каналом пары.
pub(crate) async fn conversation_is_named_turn_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    harness: &str,
) -> Result<bool, sqlx::Error> {
    if owner_id.is_nil()
        || conversation_id.is_nil()
        || !crate::quota_identity::valid_harness(harness)
    {
        return Ok(false);
    }
    let named: bool = sqlx::query_scalar(
        "select exists(
           select 1 from quota_turn_assignments a
             join quota_pair_lifecycle l
               on l.owner_id=a.owner_id and l.provider=a.subscription and l.account=a.account
            where a.owner_id=$1 and a.conversation_id=$2 and a.harness=$3
              and l.mode='named')
           or exists(
           select 1 from go_chat_bindings g
            where g.owner_id=$1 and g.conversation_id=$2 and g.harness=$3)
           or exists(
           select 1 from go_command_bindings b
             join quota_pair_lifecycle l
               on l.owner_id=$1 and l.provider='opencode' and l.account=b.account
            where b.conversation_id=$2 and b.harness=$3 and l.mode='named')",
    )
    .bind(owner_id)
    .bind(conversation_id)
    .bind(harness)
    .fetch_one(&mut *conn)
    .await?;
    Ok(named)
}

/// Проверить, что исполнение относится к разговору с именованной привязкой.
pub(crate) async fn execution_is_named_turn_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    machine_id: Uuid,
    execution_id: Uuid,
) -> Result<bool, sqlx::Error> {
    if owner_id.is_nil() || machine_id.is_nil() || execution_id.is_nil() {
        return Ok(false);
    }
    let row: Option<(Uuid, String)> = sqlx::query_as(
        "select e.conversation_id, c.harness
           from executions e
           join conversations c on c.id=e.conversation_id
          where e.id=$1 and c.owner_id=$2 and c.machine_id=$3",
    )
    .bind(execution_id)
    .bind(owner_id)
    .bind(machine_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((conversation_id, harness)) = row else {
        return Ok(false);
    };
    conversation_is_named_turn_in_tx(&mut *conn, owner_id, conversation_id, &harness).await
}

/// Явная регистрация хода именованной паре. Повтор с тем же содержимым —
/// идемпотентный replay, другое содержимое того же хода отклоняется: пара и
/// тарификация неизменяемы с момента назначения. Писатель именованного Go v1
/// заранее берёт замок владельца и использует READ COMMITTED, чтобы чтение
/// свидетельства увидело подтверждения, завершившиеся до взятия замка.
pub async fn register_turn_assignment_in_tx(
    conn: &mut PgConnection,
    request: &TurnRegistration,
    now: DateTime<Utc>,
) -> Result<TurnRegistrationOutcome, TurnAssignmentError> {
    if request.turn_id.is_nil()
        || request.owner_id.is_nil()
        || request.conversation_id.is_nil()
        || !crate::quota_identity::valid_harness(&request.harness)
        || request.pair.subscription != GO_SUBSCRIPTION
        || request.pair.validate().is_err()
    {
        return Err(TurnAssignmentError::Invalid("invalid turn registration"));
    }
    go_usage::lock_poll_pair_in_tx(&mut *conn, request.owner_id, &request.pair.account).await?;
    if !quota_lifecycle::is_named_pair_in_tx(
        &mut *conn,
        request.owner_id,
        GO_SUBSCRIPTION,
        &request.pair.account,
    )
    .await?
    {
        return Err(TurnAssignmentError::NotNamed);
    }
    // Устойчивый ID хода — существующая команда разговора; доверенную привязку
    // передаёт будущий диспетчер, здесь проверяется только её форма и владелец.
    let command: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select c.conversation_id, conv.owner_id
           from commands c join conversations conv on conv.id=c.conversation_id
          where c.id=$1",
    )
    .bind(request.turn_id)
    .fetch_optional(&mut *conn)
    .await?;
    if command != Some((request.conversation_id, request.owner_id)) {
        return Err(TurnAssignmentError::Invalid(
            "turn command does not belong to the assignment conversation",
        ));
    }
    if let Some(row) = row_for_update_in_tx(&mut *conn, request.owner_id, request.turn_id).await? {
        let existing = row.into_assignment()?;
        return if existing.owner_id == request.owner_id
            && existing.conversation_id == request.conversation_id
            && existing.harness == request.harness
            && existing.pair == request.pair
            && existing.billing == request.billing
        {
            Ok(TurnRegistrationOutcome::Replayed(existing))
        } else {
            Err(TurnAssignmentError::Conflict)
        };
    }
    // Повтор никогда не дополняет свидетельство текущим объявлением.
    let source = if request.billing == TurnBilling::Paid {
        paid_completion_source_in_tx(conn, request).await?
    } else {
        None
    };
    let evidence = match &source {
        Some(source) => assignment_evidence_in_tx(conn, source).await?,
        None => None,
    };
    let row = sqlx::query_as::<_, TurnRow>(
        "insert into quota_turn_assignments
           (turn_id, owner_id, conversation_id, harness, subscription, account,
            billing, state, registered_at, updated_at, completion_machine_id,
            completion_profile_id, completion_binding_revision, completion_account_revision,
            completion_activation_epoch, completion_restore_generation,
            confirmed_source_pin_id, through_pin_id)
         values ($1,$2,$3,$4,$5,$6,$7,'assigned',$8,$8,$9,$10,$11,$12,$13,$14,$15,$16)
         returning *",
    )
    .bind(request.turn_id)
    .bind(request.owner_id)
    .bind(request.conversation_id)
    .bind(&request.harness)
    .bind(&request.pair.subscription)
    .bind(&request.pair.account)
    .bind(request.billing.as_str())
    .bind(now)
    .bind(source.as_ref().map(|s| s.machine_id))
    .bind(source.as_ref().map(|s| s.profile_id))
    .bind(source.as_ref().map(|s| s.binding_revision))
    .bind(source.as_ref().map(|s| s.account_revision))
    .bind(source.as_ref().map(|s| s.activation_epoch))
    .bind(source.as_ref().map(|s| s.restore_generation))
    .bind(evidence.map(|e| e.source.pin_id))
    .bind(evidence.map(|e| e.through_pin_id))
    .fetch_one(&mut *conn)
    .await?;
    Ok(TurnRegistrationOutcome::Created(row.into_assignment()?))
}

/// Одна проверенная привязка для полей завершения и сопоставления с пином.
async fn paid_completion_source_in_tx<'a>(
    conn: &mut PgConnection,
    request: &'a TurnRegistration,
) -> Result<Option<AssignmentSource<'a>>, sqlx::Error> {
    let source: Option<(Uuid, Uuid, Uuid, i64, Uuid, Uuid)> = sqlx::query_as(
        "select b.machine_id, b.profile_id, b.binding_revision, b.account_revision,
                 l.activation_epoch, d.restore_generation
            from go_command_bindings b
            join commands c on c.id=b.command_id and c.machine_id=b.machine_id
            join go_chat_bindings h on h.conversation_id=b.conversation_id and h.owner_id=$2
            join machines m on m.id=b.machine_id and m.owner_id=$2
            join quota_pair_lifecycle l on l.owner_id=$2 and l.provider=$5 and l.account=$6
            join go_profile_sources d on d.machine_id=b.machine_id and d.account=b.account
            join go_account_revisions r on r.machine_id=d.machine_id and r.account=d.account
            join installation i on i.restore_generation=d.restore_generation
           where b.command_id=$1 and b.conversation_id=$3 and c.conversation_id=$3
             and c.kind='go_input' and b.kind='go_input' and b.pricing='paid'
             and b.harness=$4 and b.account=$6
             and l.mode='named' and l.polling_machine_id=b.machine_id
             and l.activation_epoch is not null and l.activation_established_at <= b.created_at
             and d.source_state='ready' and d.profile_id=b.profile_id
             and d.binding_revision=b.binding_revision and d.account_revision=b.account_revision
             and r.revision=d.account_revision",
    )
    .bind(request.turn_id)
    .bind(request.owner_id)
    .bind(request.conversation_id)
    .bind(&request.harness)
    .bind(&request.pair.subscription)
    .bind(&request.pair.account)
    .fetch_optional(conn)
    .await?;
    Ok(source.map(
        |(
            machine_id,
            profile_id,
            binding_revision,
            account_revision,
            activation_epoch,
            restore_generation,
        )| {
            AssignmentSource {
                owner_id: request.owner_id,
                account: &request.pair.account,
                machine_id,
                profile_id,
                binding_revision,
                account_revision,
                activation_epoch,
                restore_generation,
            }
        },
    ))
}

/// Возможная передача воркеру началась. Повтор не создаёт вторую попытку, а
/// отменённое до передачи назначение не оживляется.
pub async fn mark_turn_transmission_started_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    turn_id: Uuid,
    now: DateTime<Utc>,
) -> Result<TurnTransition, TurnAssignmentError> {
    let row = require_row_for_update_in_tx(&mut *conn, owner_id, turn_id).await?;
    let assignment = row.into_assignment()?;
    match assignment.state {
        TurnState::Assigned => {
            let row = sqlx::query_as::<_, TurnRow>(
                "update quota_turn_assignments
                    set state='active', transmission_started_at=$3, updated_at=$3
                  where turn_id=$1 and owner_id=$2 and state='assigned'
                  returning *",
            )
            .bind(turn_id)
            .bind(owner_id)
            .bind(now)
            .fetch_one(&mut *conn)
            .await?;
            Ok(TurnTransition::Changed(row.into_assignment()?))
        }
        TurnState::Active | TurnState::Uncertain | TurnState::Completed | TurnState::Cancelled => {
            Ok(TurnTransition::Unchanged(assignment))
        }
    }
}

/// Отсутствие квитанции само по себе не завершает ход: неясная передача
/// остаётся в нагрузке до доказанного конца или явного урегулирования.
pub async fn mark_turn_uncertain_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    turn_id: Uuid,
    now: DateTime<Utc>,
) -> Result<TurnTransition, TurnAssignmentError> {
    let row = require_row_for_update_in_tx(&mut *conn, owner_id, turn_id).await?;
    let assignment = row.into_assignment()?;
    match assignment.state {
        TurnState::Assigned | TurnState::Active => {
            let row = sqlx::query_as::<_, TurnRow>(
                "update quota_turn_assignments
                    set state='uncertain',
                        transmission_started_at=coalesce(transmission_started_at, $3),
                        updated_at=$3
                  where turn_id=$1 and owner_id=$2 and state in ('assigned','active')
                  returning *",
            )
            .bind(turn_id)
            .bind(owner_id)
            .bind(now)
            .fetch_one(&mut *conn)
            .await?;
            Ok(TurnTransition::Changed(row.into_assignment()?))
        }
        TurnState::Uncertain | TurnState::Completed | TurnState::Cancelled => {
            Ok(TurnTransition::Unchanged(assignment))
        }
    }
}

/// Доказанный отказ или отмена до `transmission_started` снимают назначение
/// без ожидающего отражения и без увеличения `completion_seq`. После возможной
/// передачи отмена назначение не удаляет.
pub async fn cancel_turn_before_transmission_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    turn_id: Uuid,
    now: DateTime<Utc>,
) -> Result<TurnTransition, TurnAssignmentError> {
    let row = require_row_for_update_in_tx(&mut *conn, owner_id, turn_id).await?;
    let assignment = row.into_assignment()?;
    if assignment.state == TurnState::Assigned && assignment.transmission_started_at.is_none() {
        let row = sqlx::query_as::<_, TurnRow>(
            "update quota_turn_assignments
                set state='cancelled', cancelled_at=$3, updated_at=$3
              where turn_id=$1 and owner_id=$2 and state='assigned'
                and transmission_started_at is null
              returning *",
        )
        .bind(turn_id)
        .bind(owner_id)
        .bind(now)
        .fetch_one(&mut *conn)
        .await?;
        Ok(TurnTransition::Changed(row.into_assignment()?))
    } else {
        Ok(TurnTransition::Unchanged(assignment))
    }
}

/// Первый подтверждённый конец переданного хода. Для платного хода в той же
/// транзакции ровно один раз продвигает `completion_seq` пары и сохраняет
/// потребность в опросе; повтор и отменённый ход счётчик не трогают.
pub async fn complete_turn_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    turn_id: Uuid,
    now: DateTime<Utc>,
) -> Result<TurnCompletion, TurnAssignmentError> {
    complete_turn_with_source_in_tx(conn, owner_id, turn_id, now, false).await
}

async fn complete_turn_with_source_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    turn_id: Uuid,
    now: DateTime<Utc>,
    synthetic: bool,
) -> Result<TurnCompletion, TurnAssignmentError> {
    if owner_id.is_nil() || turn_id.is_nil() {
        return Err(TurnAssignmentError::Invalid("invalid turn completion"));
    }
    let Some(binding) =
        turn_binding_in_tx(&mut *conn, turn_id)
            .await
            .map_err(|error| match error {
                sqlx::Error::Protocol(_) | sqlx::Error::InvalidArgument(_) => {
                    TurnAssignmentError::Invalid("invalid turn binding")
                }
                other => TurnAssignmentError::Db(other),
            })?
    else {
        return Ok(TurnCompletion::NoAssignment);
    };
    if binding.owner_id != owner_id {
        return Err(TurnAssignmentError::Invalid("turn owner mismatch"));
    }
    go_usage::lock_poll_pair_in_tx(&mut *conn, owner_id, &binding.pair.account).await?;
    let Some(row) = row_for_update_in_tx(&mut *conn, owner_id, turn_id).await? else {
        return Ok(TurnCompletion::NoAssignment);
    };
    let source = go_usage::CompletedSource {
        machine_id: row.completion_machine_id,
        profile_id: row.completion_profile_id,
        activation_epoch: row.completion_activation_epoch,
        restore_generation: row.completion_restore_generation,
        confirmed_source_pin_id: row.confirmed_source_pin_id,
        through_pin_id: row.through_pin_id,
        synthetic,
    };
    let assignment = row.into_assignment()?;
    match assignment.state {
        TurnState::Completed => {
            return Ok(TurnCompletion::Replayed { assignment });
        }
        TurnState::Cancelled => {
            return Ok(TurnCompletion::Cancelled { assignment });
        }
        TurnState::Assigned | TurnState::Active | TurnState::Uncertain => {}
    }
    match assignment.billing {
        TurnBilling::Paid => {
            let advance = go_usage::record_paid_completion_in_tx(
                &mut *conn,
                owner_id,
                &assignment.pair.account,
                source,
                now,
            )
            .await?;
            let completion_seq = u64::try_from(advance.completion_seq)
                .map_err(|_| TurnAssignmentError::Invalid("invalid completion sequence"))?;
            let row =
                sqlx::query_as::<_, TurnRow>(
                    "update quota_turn_assignments
                    set state='completed',
                        transmission_started_at=coalesce(transmission_started_at, $3),
                        completed_at=$3, completion_seq=$4, updated_at=$3
                  where turn_id=$1 and owner_id=$2
                  returning *",
                )
                .bind(turn_id)
                .bind(owner_id)
                .bind(now)
                .bind(i64::try_from(completion_seq).map_err(|_| {
                    TurnAssignmentError::Invalid("completion sequence out of range")
                })?)
                .fetch_one(&mut *conn)
                .await?;
            Ok(TurnCompletion::Completed {
                assignment: row.into_assignment()?,
                completion_seq: Some(completion_seq),
                advanced_completion: true,
                pending_refresh: advance.pending_refresh,
            })
        }
        TurnBilling::Free => {
            let row = sqlx::query_as::<_, TurnRow>(
                "update quota_turn_assignments
                    set state='completed',
                        transmission_started_at=coalesce(transmission_started_at, $3),
                        completed_at=$3, completion_seq=null, updated_at=$3
                  where turn_id=$1 and owner_id=$2
                  returning *",
            )
            .bind(turn_id)
            .bind(owner_id)
            .bind(now)
            .fetch_one(&mut *conn)
            .await?;
            Ok(TurnCompletion::Completed {
                assignment: row.into_assignment()?,
                completion_seq: None,
                advanced_completion: false,
                pending_refresh: false,
            })
        }
    }
}

/// Счётчики нагрузки пары по различимым ходам. Завершённые платные ходы ждут
/// отражения, пока их `completion_seq` больше покрытой границы успешного снимка;
/// отменённые до передачи и завершённые бесплатные не занимают слот.
pub async fn turn_workload_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    pair: &QuotaPair,
) -> Result<TurnWorkload, sqlx::Error> {
    if owner_id.is_nil() || pair.validate().is_err() {
        return Err(sqlx::Error::InvalidArgument(
            "invalid turn workload pair".into(),
        ));
    }
    // Читаем живые назначения, перенос и границы опроса из одного снимка.
    // Перенесённый ход добавляет единицу платной нагрузки и помечен как
    // неопределённый. Покрытие опроса применяется только к завершённым ходам.
    // Готовность профиля не доказывает смену подписки на прежней метке.
    // Совпавший UUID сохраняет нагрузку и при смене метки.
    let row: (i64, i64, i64, i64, i64) = sqlx::query_as(
        "with poll as (
            select source_profile_id
              from go_usage_poll_state
             where owner_id=$1 and provider=$2 and account=$3
         ), live as (
            select count(*) filter (
                     where billing='paid' and state in ('assigned','active','uncertain')
                   ) as paid,
                   count(*) filter (
                     where billing='free' and state in ('assigned','active','uncertain')
                   ) as free,
                   count(*) filter (where billing='paid' and state='uncertain') as uncertain
              from quota_turn_assignments
             where owner_id=$1 and subscription=$2 and account=$3
         ), purged as (
            select coalesce(sum(a.unresolved_paid),0)::bigint as paid
              from go_purged_paid_workload a
              left join poll p on true
             where a.owner_id=$1 and a.subscription=$2
               and (a.account=$3 or a.source_profile_id=p.source_profile_id)
         )
         select live.paid, live.free, live.uncertain, purged.paid,
                (select coalesce(sum(outstanding_paid),0)::bigint
                   from go_completed_paid_workload
                  where owner_id=$1 and provider=$2 and account=$3)
           from live cross join purged",
    )
    .bind(owner_id)
    .bind(&pair.subscription)
    .bind(&pair.account)
    .fetch_one(&mut *conn)
    .await?;
    let purged_paid = u64::try_from(row.3).unwrap_or(u64::MAX);
    Ok(TurnWorkload {
        active_paid: u64::try_from(row.0)
            .unwrap_or(u64::MAX)
            .saturating_add(purged_paid),
        awaiting_reflection_paid: u64::try_from(row.4).unwrap_or(0),
        free: u64::try_from(row.1).unwrap_or(u64::MAX),
        uncertain_paid: u64::try_from(row.2)
            .unwrap_or(u64::MAX)
            .saturating_add(purged_paid),
    })
}

/// Заранее взять строку состояния 0202 в утверждённом порядке после строки пары
/// и её advisory, но до эпизодов, очередей и изменяемых строк исполнения.
pub async fn lock_poll_state_existing_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    subscription: &str,
    account: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "select owner_id from go_usage_poll_state
          where owner_id=$1 and provider=$2 and account=$3 for update",
    )
    .bind(owner_id)
    .bind(subscription)
    .bind(account)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(())
}

/// Разбудить прямой опрос после COMMIT транзакции, сохранившей потребность.
/// Сохранённый `pending_refresh` остаётся запасным сканом, поэтому потерянный
/// сигнал не теряет запрос.
#[inline]
pub(crate) fn notify_poll_demand_after_commit() {
    crate::go_usage::notify_poll_demand();
}

#[cfg(test)]
pub(crate) mod tests;
