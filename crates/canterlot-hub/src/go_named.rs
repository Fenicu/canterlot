//! Именованная доставка OpenCode Go на хабе: устойчивая привязка чата и точная
//! неизменяемая привязка исполнений, команд и попыток передачи.
//!
//! Объявления профилей и машинные каталоги сами по себе права не дают: тип
//! [`AuthorizedGoChoice`] несёт уже принятое владельцем/политикой точное решение,
//! а модуль проверяет его совпадение с текущим объявлением, ценой и квотой и
//! записывает в транзакции вызывающего. Старый путь не получает именованные
//! команды, а старый воркер без согласованной возможности — даже их форму.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use canterlot_proto::go_declarations::valid_launch_model;
use canterlot_proto::limits::{valid_account, valid_go_binding, valid_named_go_command_outcome};
use canterlot_proto::worker::v1::{
    GoExecutionBinding, GoPricing as WirePricing, NamedGoCommandOutcome, NamedGoCommandOutcomeKind,
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::config::LimitsConfig;
use crate::conversations::{CreateError, Created, NewConversation};
use crate::delivery::LockedQueue;
use crate::delivery::dispatch::{BlockReason, DispatchOutcome, GateInputs};
use crate::delivery::receipts::{ApplyOutcome, InputReceipt, apply_input_receipt_in_tx};
use crate::delivery::submit::{QUEUE_LIMIT, SubmitError, SubmitInput, SubmittedInput};
use crate::executions::{ExecutionError, StartedExecution};
use crate::go_declarations;
use crate::model::{ExecutionState, InputState, RunSlot};
use crate::quota_identity::QuotaPair;
use crate::quota_lifecycle::{self, GO_SUBSCRIPTION};
use crate::quota_turns::{
    self, TurnAssignmentError, TurnBilling, TurnRegistration, TurnRegistrationOutcome, TurnState,
};
use crate::session::Registry;
use crate::session_tools::go_selection::{
    AccountIntent, BillingEvidence, EffectiveThresholds, ForecastVerdict, Freshness, PaidWindows,
    WindowStatus,
};
use crate::session_tools::routing::DEFAULT_EXPECTED_MINUTES;

/// Закрытый вид тарификации именованной операции.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GoPricing {
    Free,
    Paid,
}

impl GoPricing {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Paid => "paid",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "free" => Some(Self::Free),
            "paid" => Some(Self::Paid),
            _ => None,
        }
    }

    pub fn from_wire(value: i32) -> Option<Self> {
        match WirePricing::try_from(value).ok()? {
            WirePricing::Free => Some(Self::Free),
            WirePricing::Paid => Some(Self::Paid),
            WirePricing::Unspecified => None,
        }
    }

    pub fn to_wire(self) -> i32 {
        match self {
            Self::Free => WirePricing::Free as i32,
            Self::Paid => WirePricing::Paid as i32,
        }
    }
}

/// Типизированный шов #422: действующее разрешение точной пары и проверенная
/// цена модели. В выпуске без вызывающего право по умолчанию закрыто: любая
/// ошибка или отсутствие ответа запрещают действие, а не считаются согласием.
pub trait NamedAuthority: Send + Sync {
    fn authorize<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        conversation_id: Uuid,
        choice: &'a AuthorizedGoChoice,
    ) -> Pin<Box<dyn Future<Output = Result<(), NamedError>> + Send + 'a>>;

    /// Расширенный шов: проверка постоянного права, разового одобрения и
    /// происхождения команды. По умолчанию сохраняет прежний authorize.
    fn authorize_turn<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        conversation_id: Uuid,
        choice: &'a AuthorizedGoChoice,
        turn: Option<&'a crate::go_policy::NamedTurnContext>,
    ) -> Pin<Box<dyn Future<Output = Result<(), NamedError>> + Send + 'a>> {
        let _ = turn;
        self.authorize(conn, conversation_id, choice)
    }

    fn resolve_price<'a>(
        &'a self,
        conn: &'a mut PgConnection,
        owner_id: Uuid,
        model: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<GoPricing, NamedError>> + Send + 'a>>;
}

/// Закрытый шов по умолчанию: права и цена не выданы. Производственный путь
/// не подменяет его догадкой по имени модели или всегда-успешной проверкой.
#[derive(Debug, Default)]
pub struct ClosedNamedAuthority;

impl NamedAuthority for ClosedNamedAuthority {
    fn authorize<'a>(
        &'a self,
        _conn: &'a mut PgConnection,
        _conversation_id: Uuid,
        _choice: &'a AuthorizedGoChoice,
    ) -> Pin<Box<dyn Future<Output = Result<(), NamedError>> + Send + 'a>> {
        Box::pin(async { Err(NamedError::PolicyDenied("authority_unavailable")) })
    }

    fn resolve_price<'a>(
        &'a self,
        _conn: &'a mut PgConnection,
        _owner_id: Uuid,
        _model: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<GoPricing, NamedError>> + Send + 'a>> {
        Box::pin(async { Err(NamedError::PricingUnavailable) })
    }
}

/// Доверенный контекст проверки: текущее авторизованное соединение машины,
/// действующее поколение восстановления, настроенная свежесть и шов #422.
#[derive(Clone)]
pub struct NamedValidationContext {
    pub connection_id: Uuid,
    pub restore_generation: Uuid,
    pub stale_after: StdDuration,
    pub authority: Arc<dyn NamedAuthority>,
    pub turn: Option<crate::go_policy::NamedTurnContext>,
    pub bypass_soft_threshold: bool,
    pub expected_minutes: Option<i64>,
}

impl NamedValidationContext {
    pub fn closed(connection_id: Uuid, restore_generation: Uuid, stale_after: StdDuration) -> Self {
        Self {
            connection_id,
            restore_generation,
            stale_after,
            authority: Arc::new(ClosedNamedAuthority),
            turn: None,
            bypass_soft_threshold: false,
            expected_minutes: None,
        }
    }

    pub fn with_authority(
        connection_id: Uuid,
        restore_generation: Uuid,
        stale_after: StdDuration,
        authority: Arc<dyn NamedAuthority>,
    ) -> Self {
        Self {
            connection_id,
            restore_generation,
            stale_after,
            authority,
            turn: None,
            bypass_soft_threshold: false,
            expected_minutes: None,
        }
    }

    pub fn with_turn(mut self, turn: Option<crate::go_policy::NamedTurnContext>) -> Self {
        self.turn = turn;
        self
    }

    pub fn with_bypass_soft_threshold(mut self, bypass_soft_threshold: bool) -> Self {
        self.bypass_soft_threshold = bypass_soft_threshold;
        self
    }

    pub fn with_expected_minutes(mut self, expected_minutes: Option<i64>) -> Self {
        self.expected_minutes = expected_minutes;
        self
    }

    fn strict_snapshot_limit(&self) -> StdDuration {
        self.stale_after.min(StdDuration::from_secs(5 * 60))
    }
}

/// Уже авторизованный #422 точный выбор аккаунта, профиля, ревизии, машины,
/// харнесса, модели и цены. Модуль его не пересобирает и не подменяет: любое
/// расхождение с текущим объявлением или сохранённой привязкой — отказ.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AuthorizedGoChoice {
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub harness: String,
    pub account: String,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
    pub account_revision: i64,
    pub catalog_generation: i64,
    pub model: String,
    pub pricing: GoPricing,
}

impl AuthorizedGoChoice {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        owner_id: Uuid,
        machine_id: Uuid,
        harness: impl Into<String>,
        account: impl Into<String>,
        profile_id: Uuid,
        binding_revision: Uuid,
        account_revision: i64,
        catalog_generation: i64,
        model: impl Into<String>,
        pricing: GoPricing,
    ) -> Self {
        Self {
            owner_id,
            machine_id,
            harness: harness.into(),
            account: account.into(),
            profile_id,
            binding_revision,
            account_revision,
            catalog_generation,
            model: model.into(),
            pricing,
        }
    }

    pub fn binding_json(&self) -> Value {
        json!({
            "account": self.account,
            "profile_id": self.profile_id.to_string(),
            "binding_revision": self.binding_revision.to_string(),
            "harness": self.harness,
            "model": self.model,
            "pricing": self.pricing.as_str(),
        })
    }

    pub(crate) fn validate_shape(&self) -> Result<(), NamedError> {
        if self.owner_id.is_nil()
            || self.machine_id.is_nil()
            || !matches!(self.harness.as_str(), "pi" | "opencode")
            || !valid_account(&self.account)
            || self.profile_id.is_nil()
            || self.binding_revision.is_nil()
            || self.account_revision <= 0
            || self.catalog_generation <= 0
            || !valid_launch_model(&self.model)
        {
            return Err(NamedError::Invalid("invalid authorized go choice"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct NamedChatBinding {
    pub conversation_id: Uuid,
    pub owner_id: Uuid,
    pub machine_id: Uuid,
    pub harness: String,
    pub account: String,
    pub profile_id: Uuid,
    pub current_binding_revision: Uuid,
    pub last_account_revision: i64,
    pub last_catalog_generation: i64,
    /// Намерение владельца, с которым закреплён чат; у старых строк пусто.
    pub intent: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct NamedExecutionBinding {
    pub execution_id: Uuid,
    pub conversation_id: Uuid,
    pub execution_generation: i64,
    pub machine_id: Uuid,
    pub harness: String,
    pub account: String,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
    pub account_revision: i64,
    pub catalog_generation: i64,
    pub model: String,
    pub pricing: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct NamedCommandBinding {
    pub command_id: Uuid,
    pub conversation_id: Uuid,
    pub execution_id: Option<Uuid>,
    pub execution_generation: Option<i64>,
    pub machine_id: Uuid,
    pub harness: String,
    pub account: String,
    pub profile_id: Uuid,
    pub binding_revision: Uuid,
    pub account_revision: i64,
    pub catalog_generation: i64,
    pub model: String,
    pub pricing: String,
    pub kind: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartedNamedExecution {
    pub execution_id: Uuid,
    pub generation: i64,
    pub command_id: Uuid,
    pub binding: NamedExecutionBinding,
}

#[derive(Debug)]
pub enum NamedError {
    Unsupported,
    Create(CreateError),
    Invalid(&'static str),
    ConversationNotFound,
    ConversationMismatch,
    ImmutableConflict(&'static str),
    DeclarationMissing,
    DeclarationChanged(&'static str),
    ModelNotDeclared,
    PairNotNamed,
    PairConflict(&'static str),
    PricingMismatch,
    PricingUnavailable,
    PolicyDenied(&'static str),
    QuotaUnavailable(&'static str),
    FreeBlocked,
    RotationBlocked(&'static str),
    NoLiveExecution,
    GuardedCopy,
    InputState(&'static str),
    Submit(SubmitError),
    Execution(ExecutionError),
    Db(sqlx::Error),
}

impl std::fmt::Display for NamedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("named go delivery is not implemented"),
            Self::Create(error) => write!(f, "{error}"),
            Self::Invalid(reason) => write!(f, "invalid named go request: {reason}"),
            Self::ConversationNotFound => f.write_str("conversation not found"),
            Self::ConversationMismatch => f.write_str("conversation binding mismatch"),
            Self::ImmutableConflict(reason) => write!(f, "immutable conflict: {reason}"),
            Self::DeclarationMissing => f.write_str("declaration missing"),
            Self::DeclarationChanged(reason) => write!(f, "declaration changed: {reason}"),
            Self::ModelNotDeclared => f.write_str("model is not declared"),
            Self::PairNotNamed => f.write_str("pair is not named"),
            Self::PairConflict(reason) => write!(f, "named pair conflict: {reason}"),
            Self::PricingMismatch => f.write_str("pricing mismatch"),
            Self::PricingUnavailable => f.write_str("pricing is unavailable"),
            Self::PolicyDenied(reason) => write!(f, "policy refused: {reason}"),
            Self::QuotaUnavailable(reason) => write!(f, "quota unavailable: {reason}"),
            Self::FreeBlocked => f.write_str("free tier is blocked"),
            Self::RotationBlocked(reason) => write!(f, "rotation blocked: {reason}"),
            Self::NoLiveExecution => f.write_str("no live execution"),
            Self::GuardedCopy => f.write_str("guarded copy is protected"),
            Self::InputState(state) => write!(f, "input state does not allow this: {state}"),
            Self::Submit(error) => write!(f, "{error}"),
            Self::Execution(error) => write!(f, "{error}"),
            Self::Db(error) => write!(f, "database error: {error}"),
        }
    }
}

impl std::error::Error for NamedError {}

impl From<sqlx::Error> for NamedError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(error)
    }
}

impl From<SubmitError> for NamedError {
    fn from(error: SubmitError) -> Self {
        Self::Submit(error)
    }
}

impl From<ExecutionError> for NamedError {
    fn from(error: ExecutionError) -> Self {
        match error {
            ExecutionError::Db(error) => Self::Db(error),
            other => Self::Execution(other),
        }
    }
}

pub fn is_named_command_kind(kind: &str) -> bool {
    matches!(kind, "go_start" | "go_input" | "go_steer")
}

#[allow(clippy::type_complexity)]
type CommandStateRow = (
    String,
    i32,
    String,
    Option<Uuid>,
    Option<i64>,
    Option<String>,
    Value,
);

pub(crate) async fn load_designated_pair_in_tx(
    conn: &mut PgConnection,
    choice: &AuthorizedGoChoice,
) -> Result<QuotaPair, NamedError> {
    let pair = QuotaPair::new(GO_SUBSCRIPTION, &choice.account)
        .map_err(|_| NamedError::Invalid("invalid named pair"))?;
    // Возврат управляемого каталога не заменяет согласие на нативную связь.
    // Смотрим только на текущую активацию. До 0246 у закрепления нет поля восстановления.
    let lifecycle: Option<(String, Option<Uuid>, bool)> = sqlx::query_as(
        "select l.mode, l.polling_machine_id, exists(
            select from go_confirmed_source_pins p
             where (p.owner_id,p.account,p.activation_epoch,p.confirmation_id)
                 = (l.owner_id,l.account,l.activation_epoch,l.confirmation_id)
               and to_jsonb(p)->>'recovery_trial_id' is not null)
           from quota_pair_lifecycle l
          where l.owner_id=$1 and l.provider=$2 and l.account=$3",
    )
    .bind(choice.owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(&choice.account)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((mode, polling_machine, recovered)) = lifecycle else {
        return Err(NamedError::PairNotNamed);
    };
    if mode != "named" {
        return Err(NamedError::PairNotNamed);
    }
    if recovered {
        return Err(NamedError::PairConflict("native_recovery"));
    }
    if polling_machine != Some(choice.machine_id) {
        return Err(NamedError::PairConflict("polling_machine"));
    }
    let source =
        crate::go_usage::load_poll_state_in_tx(&mut *conn, choice.owner_id, &choice.account)
            .await?
            .and_then(|state| state.source);
    let Some(source) = source else {
        return Err(NamedError::DeclarationMissing);
    };
    if source.machine_id != choice.machine_id
        || source.profile_id != choice.profile_id
        || source.binding_revision != choice.binding_revision
    {
        return Err(NamedError::PairConflict("source_mismatch"));
    }
    let second_source: bool = sqlx::query_scalar(
        "select exists(
           select 1 from go_profile_sources s join machines m on m.id=s.machine_id
            where m.owner_id=$1 and s.account=$2 and s.machine_id<>$3)",
    )
    .bind(choice.owner_id)
    .bind(&choice.account)
    .bind(choice.machine_id)
    .fetch_one(&mut *conn)
    .await?;
    if second_source {
        return Err(NamedError::PairConflict("second_source"));
    }
    let legacy_conflict: bool = sqlx::query_scalar(
        "select exists(
           select 1 from machine_harnesses h join machines m on m.id=h.machine_id
            where m.owner_id=$1 and h.provider=$2 and h.account=$3 and h.machine_id<>$4
              and not exists(
                select 1 from quota_pair_legacy_scopes s
                 where s.owner_id=$1 and s.provider=$2 and s.account=$3
                   and s.machine_id=h.machine_id and s.harness=h.harness))",
    )
    .bind(choice.owner_id)
    .bind(GO_SUBSCRIPTION)
    .bind(&choice.account)
    .bind(choice.machine_id)
    .fetch_one(&mut *conn)
    .await?;
    if legacy_conflict {
        return Err(NamedError::PairConflict("legacy_assignment"));
    }
    Ok(pair)
}

#[derive(Clone, Copy)]
pub(crate) enum Forecast {
    Allow,
    Defer,
}

#[derive(Clone, Copy)]
enum ChoiceAdmission {
    Handoff {
        command_id: Uuid,
        execution_id: Uuid,
    },
    NewTurn,
    Existing,
}

fn validate_paid_windows_for_new_turn(
    windows: &PaidWindows,
    thresholds: EffectiveThresholds,
) -> Result<(), NamedError> {
    for (threshold, reading) in [
        (thresholds.five_hour, windows.five_hour.as_ref()),
        (thresholds.weekly, windows.weekly.as_ref()),
        (thresholds.monthly, windows.monthly.as_ref()),
    ] {
        if !threshold.is_finite() || !(0.0..=100.0).contains(&threshold) {
            return Err(NamedError::QuotaUnavailable("invalid_threshold"));
        }
        let Some(reading) = reading else {
            return Err(NamedError::QuotaUnavailable("missing_window"));
        };
        if reading.freshness != Freshness::Fresh {
            return Err(NamedError::QuotaUnavailable("stale_window"));
        }
        if reading.status != WindowStatus::Ok {
            return Err(NamedError::QuotaUnavailable("window_not_ok"));
        }
        if reading.used_percent >= 100.0 {
            return Err(NamedError::QuotaUnavailable("window_exhausted"));
        }
        if reading.used_percent > threshold {
            return Err(NamedError::QuotaUnavailable("over_threshold"));
        }
        if matches!(reading.forecast, ForecastVerdict::Blocked { .. }) {
            return Err(NamedError::QuotaUnavailable("forecast_blocked"));
        }
    }
    Ok(())
}

async fn validate_choice_in_tx(
    conn: &mut PgConnection,
    choice: &AuthorizedGoChoice,
    now: DateTime<Utc>,
    context: &NamedValidationContext,
) -> Result<(), NamedError> {
    validate_choice_for_admission_in_tx(conn, choice, now, context, ChoiceAdmission::Existing)
        .await
        .map(|_| ())
}

async fn validate_new_turn_choice_in_tx(
    conn: &mut PgConnection,
    choice: &AuthorizedGoChoice,
    now: DateTime<Utc>,
    context: &NamedValidationContext,
) -> Result<(), NamedError> {
    validate_choice_for_admission_in_tx(conn, choice, now, context, ChoiceAdmission::NewTurn)
        .await
        .map(|_| ())
}

struct HandoffFacts {
    assigned: bool,
    manual: bool,
}

/// Владелец, машина, пара и очередь уже захвачены. Блокируем команду,
/// затем её назначение до чтения часов и нагрузки. Старый путь без
/// назначения регистрирует ход только в диспетчере.
async fn paid_handoff_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    execution_id: Uuid,
    choice: &AuthorizedGoChoice,
) -> Result<HandoffFacts, NamedError> {
    // Правка, другое исполнение и попытка без непрерывного доказательства
    // невыхода не наследуют ручной допуск первого ввода.
    let manual: bool = sqlx::query_scalar(
        "select coalesce(c.payload#>'{go_binding,owner_start}'=jsonb_build_object(
                    'command',c.id,'input',i.id,'revision',i.revision,'execution',$2::uuid)
                and (c.payload->'go_binding')-'owner_start'=$3
                and i.input_seq=1 and i.revision=1 and p.actor='delegate'
                and p.origin='new_chat' and p.approval_id is null
                and c.dispatch_claimed_at is null
                and c.proven_unsent_through >= c.dispatch_attempt-
                    case when c.delivery_state='pending' then 1 else 0 end,false)
           from commands c join inputs i on i.command_id=c.id
           join go_command_policies p on p.command_id=c.id
          where c.id=$1 and c.kind='go_input' and p.intent='auto'
            and c.conversation_id=i.conversation_id and c.payload->>'input_id'=i.id::text
          for update of c",
    )
    .bind(command_id)
    .bind(execution_id)
    .bind(choice.binding_json())
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(NamedError::Invalid("paid Auto command mismatch"))?;
    let assigned = sqlx::query_scalar::<_, Uuid>(
        "select turn_id from quota_turn_assignments where turn_id=$1 for update",
    )
    .bind(command_id)
    .fetch_optional(conn)
    .await?
    .is_some();
    Ok(HandoffFacts { assigned, manual })
}

async fn validate_choice_for_admission_in_tx(
    conn: &mut PgConnection,
    choice: &AuthorizedGoChoice,
    now: DateTime<Utc>,
    context: &NamedValidationContext,
    admission: ChoiceAdmission,
) -> Result<Forecast, NamedError> {
    choice.validate_shape()?;
    let price = context
        .authority
        .resolve_price(&mut *conn, choice.owner_id, &choice.model)
        .await?;
    if choice.pricing != price {
        return Err(NamedError::PricingMismatch);
    }
    let Some(launch) = go_declarations::load_launch_set_in_tx(
        &mut *conn,
        choice.owner_id,
        choice.machine_id,
        context.connection_id,
        context.restore_generation,
        &choice.harness,
        &choice.account,
    )
    .await?
    else {
        return Err(NamedError::DeclarationMissing);
    };
    if launch.machine_id != choice.machine_id
        || launch.harness != choice.harness
        || launch.account != choice.account
        || launch.profile_id != choice.profile_id
        || launch.binding_revision != choice.binding_revision
        || launch.account_revision != choice.account_revision
        || launch.catalog_generation != choice.catalog_generation
    {
        return Err(NamedError::DeclarationChanged("declaration_changed"));
    }
    if !launch.models.iter().any(|model| model == &choice.model) {
        return Err(NamedError::ModelNotDeclared);
    }
    let pair = load_designated_pair_in_tx(&mut *conn, choice).await?;
    let billing = match choice.pricing {
        GoPricing::Free => BillingEvidence::Free,
        GoPricing::Paid => BillingEvidence::Paid,
    };
    let paid_auto_forecast = match admission {
        ChoiceAdmission::Existing => false,
        ChoiceAdmission::NewTurn => !context.bypass_soft_threshold,
        ChoiceAdmission::Handoff { .. } => true,
    } && choice.pricing == GoPricing::Paid
        && context
            .turn
            .as_ref()
            .is_some_and(|turn| matches!(turn.intent, crate::go_policy::NamedPolicyIntent::Auto));
    let handoff = match admission {
        ChoiceAdmission::Handoff {
            command_id,
            execution_id,
        } if paid_auto_forecast => {
            Some(paid_handoff_in_tx(conn, command_id, execution_id, choice).await?)
        }
        _ => None,
    };
    let (thresholds, turn_cost) =
        crate::go_accounts::load_choice_admission_in_tx(&mut *conn, choice.owner_id).await?;
    let now = if paid_auto_forecast {
        // Пара уже закреплена вызывающим; при ожидании замка возраст замера проверяем заново.
        crate::go_usage::lock_poll_pair_in_tx(&mut *conn, choice.owner_id, &choice.account).await?;
        sqlx::query_scalar("select clock_timestamp()")
            .fetch_one(&mut *conn)
            .await?
    } else {
        now
    };
    let request = quota_lifecycle::SelectorFactsRequest {
        owner_id: choice.owner_id,
        machine_id: choice.machine_id,
        harness: &choice.harness,
        account: &choice.account,
        pair: &pair,
        billing,
        thresholds,
        expected_minutes: context.expected_minutes.unwrap_or(DEFAULT_EXPECTED_MINUTES),
        stale_after: context.stale_after,
        turn_cost,
        now,
    };
    let facts =
        quota_lifecycle::load_named_selector_facts_in_tx(&mut *conn, &request, paid_auto_forecast)
            .await
            .map_err(|error| match error {
                quota_lifecycle::QuotaLifecycleError::Db(error) => NamedError::Db(error),
                _ => NamedError::Invalid("selector_facts"),
            })?;
    if facts.source_mode != quota_lifecycle::PairSourceMode::Named {
        return Err(NamedError::PairNotNamed);
    }
    let state =
        crate::go_usage::load_poll_state_in_tx(&mut *conn, choice.owner_id, &choice.account)
            .await?;
    if let Some(block) = crate::go_accounts::hard_access_block_from_state(state.as_ref()) {
        return Err(NamedError::QuotaUnavailable(
            crate::go_accounts::hard_access_reason(block),
        ));
    }
    match choice.pricing {
        GoPricing::Free => {
            if facts.free_block.blocked
                || facts.free_block.ambiguous_legacy
                || facts.eligibility
                    != crate::session_tools::go_selection::AccountEligibility::Eligible
            {
                return Err(NamedError::FreeBlocked);
            }
        }
        GoPricing::Paid => {
            if facts.paid_hard_hold {
                return Err(NamedError::QuotaUnavailable("paid_hard_hold"));
            }
            if !facts.snapshot_current {
                return Err(NamedError::QuotaUnavailable(
                    facts.eligibility_reason.unwrap_or("snapshot_unavailable"),
                ));
            }
            if facts.eligibility != crate::session_tools::go_selection::AccountEligibility::Eligible
            {
                return Err(NamedError::QuotaUnavailable(
                    facts.eligibility_reason.unwrap_or("ineligible"),
                ));
            }
            if facts.reserve_active {
                return Err(NamedError::QuotaUnavailable("reserve_active"));
            }
            let current = quota_lifecycle::current_go_snapshot_in_tx(
                &mut *conn,
                choice.owner_id,
                &choice.account,
                now,
                context.strict_snapshot_limit(),
            )
            .await?;
            let current = match current {
                Ok(current) => current,
                Err(reject) => return Err(NamedError::QuotaUnavailable(reject.as_str())),
            };
            let snapshot = &current.snapshot;
            if snapshot.machine_id != choice.machine_id
                || snapshot.profile_id != choice.profile_id
                || snapshot.binding_revision != choice.binding_revision
                || snapshot.connection_id != context.connection_id
                || snapshot.restore_generation != context.restore_generation
            {
                return Err(NamedError::QuotaUnavailable("snapshot_source_mismatch"));
            }
            if let Some(HandoffFacts { assigned, manual }) = handoff {
                if facts.status != crate::session_tools::go_selection::AccountStatus::Ready {
                    return Err(NamedError::QuotaUnavailable("account_not_ready"));
                }
                if !manual {
                    match validate_paid_windows_for_new_turn(&facts.windows, thresholds) {
                        Ok(()) => {}
                        Err(NamedError::QuotaUnavailable(
                            "over_threshold" | "forecast_blocked",
                        )) => return Ok(Forecast::Defer),
                        Err(error) => return Err(error),
                    }
                    // В нагрузке селектора уже есть назначенный ход. Только
                    // старый путь без назначения добавляет будущую единицу.
                    if !facts.headroom.as_ref().is_some_and(|h| {
                        if assigned {
                            h.margin > f64::from(h.turn_cost) * h.unobserved as f64
                        } else {
                            h.positive
                        }
                    }) {
                        return Ok(Forecast::Defer);
                    }
                }
            }
            if matches!(admission, ChoiceAdmission::NewTurn) {
                if !context.bypass_soft_threshold {
                    validate_paid_windows_for_new_turn(&facts.windows, thresholds)?;
                }
                if paid_auto_forecast {
                    let positive = facts
                        .headroom
                        .as_ref()
                        .is_some_and(|headroom| headroom.positive);
                    if !positive {
                        return Err(NamedError::QuotaUnavailable("score_not_positive"));
                    }
                }
            }
        }
    }
    Ok(Forecast::Allow)
}

async fn validate_effort_in_tx(
    conn: &mut PgConnection,
    choice: &AuthorizedGoChoice,
    effort: &str,
    context: &NamedValidationContext,
) -> Result<(), NamedError> {
    let Some(launch) = go_declarations::load_launch_set_in_tx(
        &mut *conn,
        choice.owner_id,
        choice.machine_id,
        context.connection_id,
        context.restore_generation,
        &choice.harness,
        &choice.account,
    )
    .await?
    else {
        return Err(NamedError::DeclarationMissing);
    };
    let Some(detail) = launch.model_detail(&choice.model) else {
        return Err(NamedError::ModelNotDeclared);
    };
    if detail.efforts.iter().any(|known| known.as_str() == effort) {
        Ok(())
    } else {
        Err(NamedError::Invalid("effort_not_declared"))
    }
}

/// Шов #422: действующая политика, права делегата и согласие владельца
/// проверяются через переданный типизированный источник; закрытый по умолчанию
/// отказ не даёт обойти проверку без явной реализации.
pub(crate) async fn recheck_policy_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    choice: &AuthorizedGoChoice,
    context: &NamedValidationContext,
) -> Result<(), NamedError> {
    context
        .authority
        .authorize_turn(&mut *conn, conversation_id, choice, context.turn.as_ref())
        .await
}

async fn recheck_new_operation_policy_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    choice: &AuthorizedGoChoice,
    context: &NamedValidationContext,
) -> Result<(), NamedError> {
    if context
        .turn
        .as_ref()
        .is_some_and(|turn| turn.persisted_command_id.is_some())
    {
        return Err(NamedError::PolicyDenied("persisted_command_not_allowed"));
    }
    recheck_policy_in_tx(&mut *conn, conversation_id, choice, context).await
}

pub(crate) async fn persist_command_policy_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    owner_id: Uuid,
    conversation_id: Uuid,
    choice: &AuthorizedGoChoice,
    context: &NamedValidationContext,
) -> Result<(), NamedError> {
    let Some(turn) = context.turn.as_ref() else {
        return Ok(());
    };
    if turn.persisted_command_id.is_some() {
        return Err(NamedError::PolicyDenied("persisted_command_not_allowed"));
    }
    crate::go_policy::persist_command_policy_in_tx(
        &mut *conn,
        command_id,
        owner_id,
        conversation_id,
        choice,
        turn,
    )
    .await
    .map_err(|error| match error {
        crate::go_policy::GoPolicyError::Db(error) => NamedError::Db(error),
        crate::go_policy::GoPolicyError::Invalid(reason) => NamedError::Invalid(reason),
        _ => NamedError::PolicyDenied("command_policy"),
    })
}

/// Назначенная публичная учётная запись чата и признак того, что воркер уже
/// подтвердил её старт в текущем исполнении и ревизии. Неподтверждённая выдача
/// остаётся назначением, а не успешным запуском.
pub async fn account_confirmation_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<(Option<String>, bool), sqlx::Error> {
    let row: Option<(String, bool)> = sqlx::query_as(
        "select b.account,
                exists(
                  select 1
                    from go_execution_bindings eb
                    join executions e on e.id=eb.execution_id
                     and e.conversation_id=eb.conversation_id
                    join commands cmd on cmd.conversation_id=eb.conversation_id
                     and cmd.execution_id=e.id
                     and cmd.execution_generation=e.generation
                     and cmd.kind='go_start'
                     and cmd.machine_id=eb.machine_id
                     and cmd.delivery_state='completed'
                     and cmd.result->>'started'='true'
                   where eb.conversation_id=b.conversation_id
                     and eb.execution_generation=e.generation
                     and eb.machine_id=b.machine_id
                     and eb.harness=b.harness
                     and eb.account=b.account
                     and eb.profile_id=b.profile_id
                     and eb.binding_revision=b.current_binding_revision
                     and e.state in ('running','stopping')
                )
           from go_chat_bindings b
          where b.conversation_id=$1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map_or((None, false), |(account, confirmed)| {
        (Some(account), confirmed)
    }))
}

pub async fn chat_binding_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<Option<NamedChatBinding>, sqlx::Error> {
    sqlx::query_as("select * from go_chat_bindings where conversation_id=$1")
        .bind(conversation_id)
        .fetch_optional(&mut *conn)
        .await
}

pub async fn command_binding_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<Option<NamedCommandBinding>, sqlx::Error> {
    sqlx::query_as("select * from go_command_bindings where command_id=$1")
        .bind(command_id)
        .fetch_optional(&mut *conn)
        .await
}

pub async fn execution_binding_in_tx(
    conn: &mut PgConnection,
    execution_id: Uuid,
) -> Result<Option<NamedExecutionBinding>, sqlx::Error> {
    sqlx::query_as("select * from go_execution_bindings where execution_id=$1")
        .bind(execution_id)
        .fetch_optional(&mut *conn)
        .await
}

/// Текущее действующее состояние модели и цены исполнения: последняя принятая
/// команда `go_input` этого же исполнения, иначе неизменяемые стартовые данные
/// исполнения. Стартовая строка исполнения остаётся закреплением старта и не
/// переписывается последующими сменами модели/цены.
pub(crate) async fn effective_named_binding_in_tx(
    conn: &mut PgConnection,
    execution_id: Uuid,
) -> Result<Option<(String, String)>, sqlx::Error> {
    let Some(execution) = execution_binding_in_tx(&mut *conn, execution_id).await? else {
        return Ok(None);
    };
    type AcceptedRow = (String, String, Uuid, String, String, Uuid, Uuid, String);
    let latest: Option<AcceptedRow> = sqlx::query_as(
        "select b.model, b.pricing, b.conversation_id, b.harness, b.account,
                b.profile_id, b.binding_revision, b.kind
           from go_command_bindings b
           join commands c on c.id=b.command_id
           join inputs i on i.command_id=c.id
          where b.execution_id=$1 and b.execution_generation=$2
            and b.kind='go_input' and c.kind='go_input'
            and i.conversation_id=b.conversation_id and i.state='accepted'
          order by i.input_seq desc, b.command_id desc
          limit 1",
    )
    .bind(execution.execution_id)
    .bind(execution.execution_generation)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((model, pricing, conversation_id, harness, account, profile_id, revision, kind)) =
        latest
    else {
        return Ok(Some((execution.model, execution.pricing)));
    };
    if kind != "go_input"
        || conversation_id != execution.conversation_id
        || harness != execution.harness
        || account != execution.account
        || profile_id != execution.profile_id
        || revision != execution.binding_revision
    {
        return Ok(None);
    }
    Ok(Some((model, pricing)))
}

pub(crate) async fn is_named_conversation_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("select exists(select 1 from go_chat_bindings where conversation_id=$1)")
        .bind(conversation_id)
        .fetch_one(&mut *conn)
        .await
}

fn stable_matches_chat(chat: &NamedChatBinding, choice: &AuthorizedGoChoice) -> bool {
    chat.owner_id == choice.owner_id
        && chat.machine_id == choice.machine_id
        && chat.harness == choice.harness
        && chat.account == choice.account
        && chat.profile_id == choice.profile_id
}

pub async fn bind_chat_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    choice: &AuthorizedGoChoice,
    now: DateTime<Utc>,
    context: &NamedValidationContext,
) -> Result<NamedChatBinding, NamedError> {
    let conv: Option<(Uuid, Uuid, String, String)> = sqlx::query_as(
        "select owner_id, machine_id, harness, model
           from conversations where id=$1 and trashed_at is null",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((conv_owner, machine_id, harness, model)) = conv else {
        return Err(NamedError::ConversationNotFound);
    };
    if conv_owner != owner_id || conv_owner != choice.owner_id {
        return Err(NamedError::ConversationMismatch);
    }
    if let Some(existing) = chat_binding_in_tx(&mut *conn, conversation_id).await? {
        if !stable_matches_chat(&existing, choice) {
            return Err(NamedError::ImmutableConflict("chat_binding"));
        }
        validate_choice_in_tx(&mut *conn, choice, now, context).await?;
        recheck_new_operation_policy_in_tx(&mut *conn, conversation_id, choice, context).await?;
        return Ok(existing);
    }
    validate_choice_in_tx(&mut *conn, choice, now, context).await?;
    recheck_new_operation_policy_in_tx(&mut *conn, conversation_id, choice, context).await?;
    if machine_id != choice.machine_id || harness != choice.harness {
        return Err(NamedError::ConversationMismatch);
    }
    sqlx::query("select id from conversations where id=$1 for no key update")
        .bind(conversation_id)
        .execute(&mut *conn)
        .await?;
    let native: bool = sqlx::query_scalar("select go_native_chat_pinned($1)")
        .bind(conversation_id)
        .fetch_one(&mut *conn)
        .await?;
    if native {
        return Err(NamedError::ImmutableConflict("native_execution"));
    }
    if model.is_empty() {
        sqlx::query("update conversations set model=$2 where id=$1")
            .bind(conversation_id)
            .bind(&choice.model)
            .execute(&mut *conn)
            .await?;
    } else if model != choice.model {
        return Err(NamedError::ConversationMismatch);
    }
    let stored_intent = context.turn.as_ref().map(|turn| match turn.intent {
        crate::go_policy::NamedPolicyIntent::Explicit => "explicit",
        crate::go_policy::NamedPolicyIntent::Auto => "auto",
    });
    let row: NamedChatBinding = sqlx::query_as(
        "insert into go_chat_bindings
           (conversation_id, owner_id, machine_id, harness, account, profile_id,
            current_binding_revision, last_account_revision, last_catalog_generation,
            intent, created_at, updated_at)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$11)
         returning *",
    )
    .bind(conversation_id)
    .bind(choice.owner_id)
    .bind(choice.machine_id)
    .bind(&choice.harness)
    .bind(&choice.account)
    .bind(choice.profile_id)
    .bind(choice.binding_revision)
    .bind(choice.account_revision)
    .bind(choice.catalog_generation)
    .bind(stored_intent)
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    Ok(row)
}

#[allow(clippy::too_many_arguments)]
pub async fn create_chat_in_tx(
    conn: &mut PgConnection,
    mut req: NewConversation,
    choice: &AuthorizedGoChoice,
    limits: LimitsConfig,
    correlation_id: Uuid,
    registry: &Registry,
    context: &NamedValidationContext,
) -> Result<Created, NamedError> {
    if req.owner_id != choice.owner_id
        || req.machine_id != choice.machine_id
        || req.harness != choice.harness
    {
        return Err(NamedError::ConversationMismatch);
    }
    validate_choice_in_tx(&mut *conn, choice, Utc::now(), context).await?;
    validate_effort_in_tx(&mut *conn, choice, &req.effort, context).await?;
    let start = req.start;
    req.start = false;
    req.model = choice.model.clone();
    let owner_original = req.resume_native_id.is_none()
        && req.parent.is_none()
        && req.worktree_source.is_none()
        && req.branch_from.is_none()
        && !req.canonical_workdir;
    let mut created = crate::conversations::create_named_in_tx(
        conn,
        req,
        limits,
        correlation_id,
        registry,
        None,
        owner_original,
    )
    .await
    .map_err(|error| match error {
        CreateError::Db(error) => NamedError::Db(error),
        other => NamedError::Create(other),
    })?;
    let now = Utc::now();
    bind_chat_in_tx(
        conn,
        choice.owner_id,
        created.conversation_id,
        choice,
        now,
        context,
    )
    .await?;
    if start {
        let started = start_execution_in_tx(
            conn,
            choice.owner_id,
            created.conversation_id,
            choice,
            correlation_id,
            now,
            context,
        )
        .await?;
        created.execution = Some(StartedExecution {
            execution_id: started.execution_id,
            generation: started.generation,
            command_id: started.command_id,
        });
    }
    let (go_account, go_confirmed) =
        account_confirmation_in_tx(&mut *conn, created.conversation_id).await?;
    created.go_account = go_account;
    created.go_confirmed = go_confirmed;
    crate::conversations::emit_created_in_tx(
        &mut *conn,
        choice.owner_id,
        created.conversation_id,
        correlation_id,
    )
    .await?;
    Ok(created)
}

pub async fn start_execution_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    choice: &AuthorizedGoChoice,
    correlation_id: Uuid,
    now: DateTime<Utc>,
    context: &NamedValidationContext,
) -> Result<StartedNamedExecution, NamedError> {
    validate_choice_in_tx(&mut *conn, choice, now, context).await?;
    recheck_new_operation_policy_in_tx(&mut *conn, conversation_id, choice, context).await?;
    let chat = chat_binding_in_tx(&mut *conn, conversation_id)
        .await?
        .ok_or(NamedError::ConversationNotFound)?;
    if chat.owner_id != owner_id || !stable_matches_chat(&chat, choice) {
        return Err(NamedError::ImmutableConflict("chat_binding"));
    }
    let conv: Option<(Uuid, Uuid, String, String, Option<Value>, String)> = sqlx::query_as(
        "select owner_id, machine_id, harness, model, pending_settings, effort
           from conversations where id=$1 and trashed_at is null",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((conv_owner, machine_id, harness, model, pending, effort)) = conv else {
        return Err(NamedError::ConversationNotFound);
    };
    if conv_owner != owner_id
        || machine_id != chat.machine_id
        || harness != chat.harness
        || machine_id != choice.machine_id
        || harness != choice.harness
    {
        return Err(NamedError::ConversationMismatch);
    }
    // Именованный запуск всегда стартует в текущей сохранённой привязке.
    // Ожидаемая смена модели/усилия едет в связанной команде ввода и применяется
    // один раз после её принятия, а не подменяет старт и не оставляет сирот.
    if model != choice.model {
        let pending_model = pending
            .as_ref()
            .and_then(|value| value.get("model"))
            .and_then(Value::as_str);
        if pending_model == Some(choice.model.as_str()) {
            return Err(NamedError::ImmutableConflict("pending_model"));
        }
        return Err(NamedError::ConversationMismatch);
    }
    validate_effort_in_tx(&mut *conn, choice, &effort, context).await?;
    if choice.binding_revision != chat.current_binding_revision {
        if choice.account_revision <= chat.last_account_revision {
            return Err(NamedError::DeclarationChanged("binding_revision"));
        }
        if crate::executions::live(&mut *conn, conversation_id)
            .await?
            .is_some()
        {
            return Err(NamedError::RotationBlocked("old_execution_live"));
        }
        let pending_old: bool = sqlx::query_scalar(
            "select exists(
               select 1 from go_command_bindings b
                 join commands c on c.id=b.command_id
                where b.conversation_id=$1 and b.binding_revision<>$2
                  and c.delivery_state<>'completed')",
        )
        .bind(conversation_id)
        .bind(choice.binding_revision)
        .fetch_one(&mut *conn)
        .await?;
        if pending_old {
            return Err(NamedError::RotationBlocked("old_revision_pending"));
        }
        let active_old: bool = sqlx::query_scalar(
            "select exists(
               select 1 from go_command_bindings b
                 join quota_turn_assignments a on a.turn_id=b.command_id
                where b.conversation_id=$1 and b.binding_revision<>$2
                  and a.state in ('assigned','active','uncertain'))",
        )
        .bind(conversation_id)
        .bind(choice.binding_revision)
        .fetch_one(&mut *conn)
        .await?;
        if active_old {
            return Err(NamedError::RotationBlocked("old_turn_active"));
        }
    } else {
        if choice.account_revision < chat.last_account_revision {
            return Err(NamedError::DeclarationChanged("account_revision"));
        }
        if choice.catalog_generation < chat.last_catalog_generation {
            return Err(NamedError::DeclarationChanged("catalog_generation"));
        }
    }
    let started =
        crate::executions::start_named_in_tx(&mut *conn, owner_id, conversation_id, correlation_id)
            .await?;
    let actual_model: String = sqlx::query_scalar("select model from conversations where id=$1")
        .bind(conversation_id)
        .fetch_one(&mut *conn)
        .await?;
    if actual_model != choice.model {
        return Err(NamedError::ConversationMismatch);
    }
    let binding: NamedExecutionBinding = sqlx::query_as(
        "insert into go_execution_bindings
           (execution_id, conversation_id, execution_generation, machine_id, harness,
            account, profile_id, binding_revision, account_revision, catalog_generation,
            model, pricing, created_at)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)
         returning *",
    )
    .bind(started.execution_id)
    .bind(conversation_id)
    .bind(started.generation)
    .bind(choice.machine_id)
    .bind(&choice.harness)
    .bind(&choice.account)
    .bind(choice.profile_id)
    .bind(choice.binding_revision)
    .bind(choice.account_revision)
    .bind(choice.catalog_generation)
    .bind(&choice.model)
    .bind(choice.pricing.as_str())
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    let binding_json = serde_json::to_value(choice.binding_json())
        .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    let updated = sqlx::query(
        "update commands
            set kind='go_start',
                dispatch_attempt=greatest(dispatch_attempt, 1),
                payload = payload || jsonb_build_object(
                  'conversation_id', $2::text,
                  'go_binding', $3::jsonb)
          where id=$1 and kind='start_execution' and execution_id=$4 and execution_generation=$5
            and payload->>'model'=$6 and payload->>'harness'=$7",
    )
    .bind(started.command_id)
    .bind(conversation_id.to_string())
    .bind(&binding_json)
    .bind(started.execution_id)
    .bind(started.generation)
    .bind(&choice.model)
    .bind(&choice.harness)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if updated != 1 {
        return Err(NamedError::Invalid("start command not found"));
    }
    sqlx::query(
        "insert into go_command_bindings
           (command_id, conversation_id, execution_id, execution_generation, machine_id,
            harness, account, profile_id, binding_revision, account_revision,
            catalog_generation, model, pricing, kind, created_at)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,'go_start',$14)",
    )
    .bind(started.command_id)
    .bind(conversation_id)
    .bind(started.execution_id)
    .bind(started.generation)
    .bind(choice.machine_id)
    .bind(&choice.harness)
    .bind(&choice.account)
    .bind(choice.profile_id)
    .bind(choice.binding_revision)
    .bind(choice.account_revision)
    .bind(choice.catalog_generation)
    .bind(&choice.model)
    .bind(choice.pricing.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    persist_command_policy_in_tx(
        &mut *conn,
        started.command_id,
        owner_id,
        conversation_id,
        choice,
        context,
    )
    .await?;
    sqlx::query(
        "update go_chat_bindings
            set current_binding_revision=$2,
                last_account_revision=greatest(last_account_revision,$3),
                last_catalog_generation=greatest(last_catalog_generation,$4),
                updated_at=$5
          where conversation_id=$1",
    )
    .bind(conversation_id)
    .bind(choice.binding_revision)
    .bind(choice.account_revision)
    .bind(choice.catalog_generation)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(StartedNamedExecution {
        execution_id: started.execution_id,
        generation: started.generation,
        command_id: started.command_id,
        binding,
    })
}

pub async fn submit_input_in_tx(
    conn: &mut PgConnection,
    req: &SubmitInput,
    choice: &AuthorizedGoChoice,
    now: DateTime<Utc>,
    context: &NamedValidationContext,
) -> Result<SubmittedInput, NamedError> {
    submit_input_with_effort_in_tx(conn, req, choice, now, context, None).await
}

async fn legacy_submit_intent_matches_in_tx(
    conn: &mut PgConnection,
    submitted: &SubmittedInput,
    req: &SubmitInput,
    choice: &AuthorizedGoChoice,
    target_effort: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let Some(binding) = command_binding_in_tx(&mut *conn, submitted.command_id).await? else {
        return Ok(false);
    };
    if binding.kind != "go_input"
        || binding.conversation_id != req.conversation_id
        || binding.machine_id != choice.machine_id
        || binding.harness != choice.harness
        || binding.account != choice.account
        || binding.profile_id != choice.profile_id
        || binding.binding_revision != choice.binding_revision
        || binding.account_revision != choice.account_revision
        || binding.catalog_generation != choice.catalog_generation
        || binding.model != choice.model
        || binding.pricing != choice.pricing.as_str()
    {
        return Ok(false);
    }
    let Some(payload): Option<Value> = sqlx::query_scalar(
        "select payload from commands where id=$1 and conversation_id=$2 and kind='go_input'",
    )
    .bind(submitted.command_id)
    .bind(req.conversation_id)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(false);
    };
    let sent_effort = payload
        .pointer("/settings/effort")
        .and_then(Value::as_str)
        .filter(|effort| !effort.is_empty());
    let current_effort: String = sqlx::query_scalar("select effort from conversations where id=$1")
        .bind(req.conversation_id)
        .fetch_one(&mut *conn)
        .await?;
    let original_effort = sent_effort.unwrap_or(current_effort.as_str());
    let requested_effort = target_effort.unwrap_or(current_effort.as_str());
    Ok(requested_effort == original_effort)
}

async fn reconcile_rejected_named_settings_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    rejected_settings: &Value,
    rejected_settings_rev: Option<i64>,
) -> Result<(), sqlx::Error> {
    let Some(rejected) = rejected_settings.as_object() else {
        return Ok(());
    };
    if rejected.is_empty() {
        return Ok(());
    }
    let row: Option<(Value, i64)> =
        sqlx::query_as("select pending_settings, settings_rev from conversations where id=$1")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((pending_value, current_rev)) = row else {
        return Ok(());
    };
    // Более новая ревизия настроек уже перекрыла настройки отклонённой команды.
    if rejected_settings_rev.is_some_and(|rejected_rev| rejected_rev < current_rev) {
        return Ok(());
    }
    if pending_value
        .as_object()
        .is_none_or(serde_json::Map::is_empty)
    {
        return Ok(());
    }
    let mut pending = pending_value.clone();
    let active_rows: Vec<Value> = sqlx::query_scalar(
        "select c.payload->'settings'
           from inputs i
           join commands c on c.id=i.command_id
          where i.conversation_id=$1
            and c.kind='go_input'
            and i.state in ('queued','dispatched','on_machine','transmitting','acceptance_unconfirmed')
            and c.payload ? 'settings'
          order by i.input_seq asc, i.id asc",
    )
    .bind(conversation_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut active = serde_json::Map::new();
    for row in active_rows {
        if let Some(settings) = row.as_object() {
            for key in ["model", "effort"] {
                if let Some(value) = settings.get(key).filter(|value| value.is_string()) {
                    active.insert(key.to_owned(), value.clone());
                }
            }
        }
    }
    for key in ["model", "effort"] {
        let Some(rejected_value) = rejected.get(key).filter(|value| value.is_string()) else {
            continue;
        };
        if let Some(active_value) = active.get(key) {
            pending[key] = active_value.clone();
        } else if pending.get(key) == Some(rejected_value) {
            pending
                .as_object_mut()
                .expect("pending settings object")
                .remove(key);
        }
    }
    if pending != pending_value {
        sqlx::query("update conversations set pending_settings=$2 where id=$1")
            .bind(conversation_id)
            .bind(&pending)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

enum SubmitIdempotency<'a> {
    Legacy,
    OwnerFresh(&'a [u8]),
}

/// Ввод именованного чата с необязательным явным усилием цели. Усилие
/// проверяется по точному объявлению целевой модели и едет в настройках той же
/// связанной команды; без него сохраняется действующее усилие беседы только
/// тогда, когда целевая модель его объявляет, иначе ввод отклоняется.
pub async fn submit_input_with_effort_in_tx(
    conn: &mut PgConnection,
    req: &SubmitInput,
    choice: &AuthorizedGoChoice,
    now: DateTime<Utc>,
    context: &NamedValidationContext,
    target_effort: Option<&str>,
) -> Result<SubmittedInput, NamedError> {
    submit_input_with_effort_impl_in_tx(
        conn,
        req,
        choice,
        now,
        context,
        target_effort,
        SubmitIdempotency::Legacy,
    )
    .await
}

/// Свежий ввод владельца: неизменяемый отпечаток исходного запроса и запись
/// общего ключа остаются внешней транзакции идемпотентности.
pub(crate) async fn submit_owner_input_with_effort_in_tx(
    conn: &mut PgConnection,
    req: &SubmitInput,
    choice: &AuthorizedGoChoice,
    now: DateTime<Utc>,
    context: &NamedValidationContext,
    target_effort: Option<&str>,
    owner_request_hash: &[u8],
) -> Result<SubmittedInput, NamedError> {
    submit_input_with_effort_impl_in_tx(
        conn,
        req,
        choice,
        now,
        context,
        target_effort,
        SubmitIdempotency::OwnerFresh(owner_request_hash),
    )
    .await
}

async fn submit_input_with_effort_impl_in_tx(
    conn: &mut PgConnection,
    req: &SubmitInput,
    choice: &AuthorizedGoChoice,
    now: DateTime<Utc>,
    context: &NamedValidationContext,
    target_effort: Option<&str>,
    idempotency: SubmitIdempotency<'_>,
) -> Result<SubmittedInput, NamedError> {
    recheck_new_operation_policy_in_tx(&mut *conn, req.conversation_id, choice, context).await?;
    let chat = chat_binding_in_tx(&mut *conn, req.conversation_id)
        .await?
        .ok_or(NamedError::ConversationNotFound)?;
    if chat.owner_id != req.owner_id || !stable_matches_chat(&chat, choice) {
        return Err(NamedError::ImmutableConflict("chat_binding"));
    }
    if chat.current_binding_revision != choice.binding_revision {
        return Err(NamedError::DeclarationChanged("binding_revision"));
    }
    crate::delivery::submit::validate_message_content(&req.content, false)?;
    crate::idempotency::validate_key(&req.idempotency_key).map_err(NamedError::Invalid)?;
    let (hash, record_hash) = match idempotency {
        SubmitIdempotency::Legacy => {
            let legacy_hash = crate::idempotency::request_hash(
                "submit_input",
                &json!({"conversation_id": req.conversation_id, "content": req.content}),
            );
            let hash = crate::idempotency::request_hash(
                "submit_input",
                &json!({
                    "conversation_id": req.conversation_id,
                    "content": req.content,
                    "go_binding": choice.binding_json(),
                    "machine_id": choice.machine_id,
                    "target_effort": target_effort,
                }),
            );
            match crate::idempotency::lookup(
                &mut *conn,
                req.owner_id,
                &req.idempotency_key,
                "submit_input",
                &hash,
            )
            .await?
            {
                crate::idempotency::Begin::Replay(response) => {
                    return serde_json::from_value(response)
                        .map_err(|error| NamedError::Db(sqlx::Error::Decode(Box::new(error))));
                }
                crate::idempotency::Begin::Conflict => {
                    // Старые записи хешировали только беседу и текст. Такой повтор
                    // допустим лишь после сверки неизменяемого намерения с исходной
                    // командой; изменённые усилие или модель остаются конфликтом.
                    match crate::idempotency::lookup(
                        &mut *conn,
                        req.owner_id,
                        &req.idempotency_key,
                        "submit_input",
                        &legacy_hash,
                    )
                    .await?
                    {
                        crate::idempotency::Begin::Replay(response) => {
                            let submitted: SubmittedInput = serde_json::from_value(response)
                                .map_err(|error| {
                                    NamedError::Db(sqlx::Error::Decode(Box::new(error)))
                                })?;
                            if !legacy_submit_intent_matches_in_tx(
                                &mut *conn,
                                &submitted,
                                req,
                                choice,
                                target_effort,
                            )
                            .await?
                            {
                                return Err(NamedError::ImmutableConflict("idempotency"));
                            }
                            return Ok(submitted);
                        }
                        _ => return Err(NamedError::ImmutableConflict("idempotency")),
                    }
                }
                crate::idempotency::Begin::New => {}
            }
            (hash.clone(), Some(hash))
        }
        SubmitIdempotency::OwnerFresh(owner_hash) => (owner_hash.to_vec(), None),
    };
    validate_new_turn_choice_in_tx(&mut *conn, choice, now, context).await?;
    #[derive(sqlx::FromRow)]
    struct QueueRow {
        next_input_seq: i64,
        closed: bool,
        machine_id: Uuid,
        harness: String,
        owner_id: Uuid,
        model: String,
        effort: String,
        settings_rev: i64,
        pending_settings: Value,
        trashed: bool,
    }
    let row: QueueRow = sqlx::query_as(
        "select q.next_input_seq, q.closed, c.machine_id, c.harness, c.owner_id,
                c.model, c.effort, c.settings_rev, c.pending_settings,
                (c.trashed_at is not null) as trashed
           from queue_state q join conversations c on c.id=q.conversation_id
          where q.conversation_id=$1
          for update of q",
    )
    .bind(req.conversation_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(NamedError::ConversationNotFound)?;
    if row.owner_id != req.owner_id
        || row.machine_id != chat.machine_id
        || row.harness != chat.harness
    {
        return Err(NamedError::ConversationMismatch);
    }
    if row.trashed {
        return Err(NamedError::ConversationNotFound);
    }
    if row.closed {
        return Err(NamedError::Invalid("conversation_closed"));
    }
    let model_switch = row.model != choice.model;
    let target_effort = match target_effort {
        Some(effort) if effort.trim().is_empty() => {
            return Err(NamedError::Invalid("effort_not_declared"));
        }
        Some(effort) => effort.to_owned(),
        None => row.effort.clone(),
    };
    validate_effort_in_tx(&mut *conn, choice, &target_effort, context).await?;
    let effort_switch = target_effort != row.effort;
    match crate::guarded_copy::refuse_if_guarded_in_tx(&mut *conn, req.conversation_id).await {
        Ok(()) => {}
        Err(crate::guarded_copy::GuardedCopyError::Protected) => {
            return Err(NamedError::Submit(SubmitError::GuardedCopy));
        }
        Err(crate::guarded_copy::GuardedCopyError::Db(error)) => {
            return Err(NamedError::Db(error));
        }
        Err(other) => return Err(NamedError::Db(other.into())),
    }
    let reserved = crate::rewinds::reserved_bytes(&mut *conn, req.conversation_id).await?;
    if reserved > 0 {
        crate::delivery::submit::check_bounds_reserving(&req.content, reserved)?;
    }
    let queued: i64 = sqlx::query_scalar(
        "select count(*) from inputs where conversation_id=$1
           and state in ('queued','dispatched','on_machine')",
    )
    .bind(req.conversation_id)
    .fetch_one(&mut *conn)
    .await?;
    if queued >= QUEUE_LIMIT {
        return Err(NamedError::Submit(SubmitError::QueueFull {
            limit: QUEUE_LIMIT,
        }));
    }
    let settings_change = model_switch || effort_switch;
    let mut settings_rev = row.settings_rev;
    if settings_change {
        let mut pending = if row.pending_settings.is_object() {
            row.pending_settings.clone()
        } else {
            json!({})
        };
        let mut pending_changed = false;
        if model_switch
            && pending.get("model").and_then(Value::as_str) != Some(choice.model.as_str())
        {
            pending["model"] = json!(choice.model);
            pending_changed = true;
        }
        if effort_switch
            && pending.get("effort").and_then(Value::as_str) != Some(target_effort.as_str())
        {
            pending["effort"] = json!(target_effort);
            pending_changed = true;
        }
        if pending_changed {
            settings_rev += 1;
            sqlx::query(
                "update conversations set pending_settings=$2, settings_rev=$3 where id=$1",
            )
            .bind(req.conversation_id)
            .bind(&pending)
            .bind(settings_rev)
            .execute(&mut *conn)
            .await?;
        }
    }
    let input_id = Uuid::now_v7();
    let command_id = Uuid::now_v7();
    let input_seq = row.next_input_seq;
    let content =
        serde_json::to_value(&req.content).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    let mut payload = json!({
        "input_id": input_id,
        "conversation_id": req.conversation_id,
        "content": content,
        "go_binding": choice.binding_json(),
    });
    if settings_change {
        let mut settings = serde_json::Map::new();
        if model_switch {
            settings.insert("model".to_owned(), json!(choice.model));
        }
        if effort_switch {
            settings.insert("effort".to_owned(), json!(target_effort));
        }
        payload["settings"] = Value::Object(settings);
        payload["settings_rev"] = json!(settings_rev);
    }
    sqlx::query("update queue_state set next_input_seq=next_input_seq+1 where conversation_id=$1")
        .bind(req.conversation_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "insert into commands
           (id, machine_id, conversation_id, kind, delivery_state, dispatch_attempt, payload)
         values ($1,$2,$3,'go_input','held',0,$4)",
    )
    .bind(command_id)
    .bind(row.machine_id)
    .bind(req.conversation_id)
    .bind(&payload)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "insert into go_command_bindings
           (command_id, conversation_id, execution_id, execution_generation, machine_id,
            harness, account, profile_id, binding_revision, account_revision,
            catalog_generation, model, pricing, kind, created_at)
         values ($1,$2,null,null,$3,$4,$5,$6,$7,$8,$9,$10,$11,'go_input',$12)",
    )
    .bind(command_id)
    .bind(req.conversation_id)
    .bind(choice.machine_id)
    .bind(&choice.harness)
    .bind(&choice.account)
    .bind(choice.profile_id)
    .bind(choice.binding_revision)
    .bind(choice.account_revision)
    .bind(choice.catalog_generation)
    .bind(&choice.model)
    .bind(choice.pricing.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    persist_command_policy_in_tx(
        &mut *conn,
        command_id,
        req.owner_id,
        req.conversation_id,
        choice,
        context,
    )
    .await?;
    sqlx::query(
        "insert into inputs
           (id, conversation_id, owner_id, input_seq, idempotency_key, content, state,
            command_id, received_at, client_idempotency_key, submission_hash, origin,
            owner_authored, direct_owner_input)
         values ($1,$2,$3,$4,$5,$6,'queued',$7,$8,$9,$10,$11,$12,false)",
    )
    .bind(input_id)
    .bind(req.conversation_id)
    .bind(req.owner_id)
    .bind(input_seq)
    .bind(&req.idempotency_key)
    .bind(&content)
    .bind(command_id)
    .bind(req.received_at)
    .bind(&req.idempotency_key)
    .bind(&hash)
    .bind(&req.origin)
    .bind(req.origin.is_none())
    .execute(&mut *conn)
    .await?;
    let submitted = SubmittedInput {
        input_id,
        input_seq,
        command_id,
        state: InputState::Queued,
        go_account: Some(choice.account.clone()),
        go_confirmed: false,
    };
    let event = crate::events::append(
        &mut *conn,
        crate::events::NewEvent {
            scope: crate::events::Scope::Conversation {
                id: req.conversation_id,
            },
            kind: "input_queued",
            conversation_id: Some(req.conversation_id),
            execution_id: None,
            payload: json!({
                "input_id": input_id,
                "input_seq": input_seq,
                "idempotency_key": req.idempotency_key,
                "state": "queued",
                "content": content,
                "origin": req.origin,
            }),
            correlation_id: req.correlation_id,
        },
    )
    .await?;
    sqlx::query("update inputs set created_seq=$2, created_at=$3 where id=$1")
        .bind(input_id)
        .bind(event.scope_seq)
        .bind(event.committed_at)
        .execute(&mut *conn)
        .await?;
    if let Some(record_hash) = record_hash {
        let response = serde_json::to_value(&submitted)
            .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
        if !crate::idempotency::record(
            &mut *conn,
            req.owner_id,
            &req.idempotency_key,
            "submit_input",
            &record_hash,
            &response,
            Some(req.conversation_id),
        )
        .await?
        {
            return Err(NamedError::Submit(SubmitError::KeyRaceLost));
        }
    }
    Ok(submitted)
}

#[allow(clippy::too_many_arguments)]
pub async fn steer_input_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    input_id: Uuid,
    choice: &AuthorizedGoChoice,
    correlation_id: Uuid,
    now: DateTime<Utc>,
    context: &NamedValidationContext,
) -> Result<Uuid, NamedError> {
    validate_choice_in_tx(&mut *conn, choice, now, context).await?;
    recheck_new_operation_policy_in_tx(&mut *conn, conversation_id, choice, context).await?;
    let chat = chat_binding_in_tx(&mut *conn, conversation_id)
        .await?
        .ok_or(NamedError::ConversationNotFound)?;
    if chat.owner_id != owner_id || !stable_matches_chat(&chat, choice) {
        return Err(NamedError::ImmutableConflict("chat_binding"));
    }
    if chat.current_binding_revision != choice.binding_revision {
        return Err(NamedError::DeclarationChanged("binding_revision"));
    }
    let queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(NamedError::ConversationNotFound)?;
    if queue.closed {
        return Err(NamedError::Invalid("conversation_closed"));
    }
    match crate::guarded_copy::refuse_if_guarded_in_tx(&mut *conn, conversation_id).await {
        Ok(()) => {}
        Err(crate::guarded_copy::GuardedCopyError::Protected) => {
            return Err(NamedError::GuardedCopy);
        }
        Err(crate::guarded_copy::GuardedCopyError::Db(error)) => {
            return Err(NamedError::Db(error));
        }
        Err(other) => return Err(NamedError::Db(other.into())),
    }
    let target: Option<(String, Uuid)> = sqlx::query_as(
        "select i.state, i.command_id from inputs i
          where i.id=$1 and i.conversation_id=$2 and i.quota_wake_revoked_at is null",
    )
    .bind(input_id)
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let (state, target_command) = target.ok_or(NamedError::ConversationNotFound)?;
    if state != InputState::Queued.as_str() {
        return Err(NamedError::InputState("input_not_queued"));
    }
    let live = crate::executions::live(&mut *conn, conversation_id)
        .await?
        .ok_or(NamedError::NoLiveExecution)?;
    if live.2 != crate::model::ExecutionState::Running {
        return Err(NamedError::NoLiveExecution);
    }
    let (execution_id, generation, _) = live;
    let target_binding = command_binding_in_tx(&mut *conn, target_command)
        .await?
        .ok_or(NamedError::ImmutableConflict("steer_binding"))?;
    if target_binding.kind != "go_input"
        || target_binding.conversation_id != conversation_id
        || target_binding.machine_id != choice.machine_id
        || target_binding.harness != choice.harness
        || target_binding.account != choice.account
        || target_binding.profile_id != choice.profile_id
        || target_binding.binding_revision != choice.binding_revision
        || target_binding.account_revision != choice.account_revision
        || target_binding.catalog_generation != choice.catalog_generation
        || target_binding.model != choice.model
        || target_binding.pricing != choice.pricing.as_str()
    {
        return Err(NamedError::ImmutableConflict("steer_binding"));
    }
    let execution_binding = execution_binding_in_tx(&mut *conn, execution_id)
        .await?
        .ok_or(NamedError::ImmutableConflict("steer_binding"))?;
    if execution_binding.conversation_id != conversation_id
        || execution_binding.machine_id != choice.machine_id
        || execution_binding.harness != choice.harness
        || execution_binding.account != choice.account
        || execution_binding.profile_id != choice.profile_id
        || execution_binding.binding_revision != choice.binding_revision
    {
        return Err(NamedError::RotationBlocked("old_revision_live"));
    }
    let (conversation_model, pending_settings): (String, Value) =
        sqlx::query_as("select model, pending_settings from conversations where id=$1")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    if pending_settings
        .get("model")
        .is_some_and(|value| !value.is_null())
        || pending_settings
            .get("effort")
            .is_some_and(|value| !value.is_null())
        || conversation_model != choice.model
    {
        return Err(NamedError::ImmutableConflict("steer_binding"));
    }
    let Some((effective_model, effective_pricing)) =
        effective_named_binding_in_tx(&mut *conn, execution_id).await?
    else {
        return Err(NamedError::ImmutableConflict("steer_binding"));
    };
    if effective_model != choice.model || effective_pricing != choice.pricing.as_str() {
        return Err(NamedError::ImmutableConflict("steer_binding"));
    }
    let running_input = match queue.slot()? {
        RunSlot::Running { input_id } => input_id,
        _ => return Err(NamedError::NoLiveExecution),
    };
    let running_command_id: Uuid = sqlx::query_scalar("select command_id from inputs where id=$1")
        .bind(running_input)
        .fetch_one(&mut *conn)
        .await?;
    if let Some(existing) = sqlx::query_scalar::<_, Uuid>(
        "select id from commands where kind='go_steer' and target_command_id=$1
           and delivery_state<>'completed' order by created_at, id limit 1",
    )
    .bind(target_command)
    .fetch_optional(&mut *conn)
    .await?
    {
        return Ok(existing);
    }
    let content: Value = sqlx::query_scalar("select content from inputs where id=$1")
        .bind(input_id)
        .fetch_one(&mut *conn)
        .await?;
    let steer_id = Uuid::now_v7();
    let payload = json!({
        "input_id": input_id,
        "conversation_id": conversation_id,
        "content": content,
        "attachment_ids": [],
        "note_ids": [],
        "expected_running_command_id": running_command_id.to_string(),
        "go_binding": choice.binding_json(),
    });
    sqlx::query(
        "insert into commands
           (id, machine_id, conversation_id, execution_id, execution_generation, kind,
            payload, target_command_id, delivery_state, dispatch_attempt)
         values ($1,$2,$3,$4,$5,'go_steer',$6,$7,'pending',1)",
    )
    .bind(steer_id)
    .bind(chat.machine_id)
    .bind(conversation_id)
    .bind(execution_id)
    .bind(generation)
    .bind(&payload)
    .bind(target_command)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "insert into go_command_bindings
           (command_id, conversation_id, execution_id, execution_generation, machine_id,
            harness, account, profile_id, binding_revision, account_revision,
            catalog_generation, model, pricing, kind, created_at)
         values ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,'go_steer',$14)",
    )
    .bind(steer_id)
    .bind(conversation_id)
    .bind(execution_id)
    .bind(generation)
    .bind(choice.machine_id)
    .bind(&choice.harness)
    .bind(&choice.account)
    .bind(choice.profile_id)
    .bind(choice.binding_revision)
    .bind(choice.account_revision)
    .bind(choice.catalog_generation)
    .bind(&choice.model)
    .bind(choice.pricing.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    persist_command_policy_in_tx(
        &mut *conn,
        steer_id,
        owner_id,
        conversation_id,
        choice,
        context,
    )
    .await?;
    sqlx::query("select pg_notify('canterlot_outbox', $1::text)")
        .bind(chat.machine_id.to_string())
        .execute(&mut *conn)
        .await?;
    crate::events::append(
        &mut *conn,
        crate::events::NewEvent {
            scope: crate::events::Scope::Conversation {
                id: conversation_id,
            },
            kind: "input_state_changed",
            conversation_id: Some(conversation_id),
            execution_id: Some(execution_id),
            payload: json!({
                "input_id": input_id,
                "state": "queued",
                "cause": "steer_requested",
                "command_id": steer_id,
            }),
            correlation_id,
        },
    )
    .await?;
    Ok(steer_id)
}

/// Точный выбор продолжения именованного чата после пробуждения. Берём только
/// фактически принятую команду ввода того же живого исполнения, поколения,
/// профиля и ревизии; порядок задаёт монотонный `input_seq`, а не время или UUID.
/// Текущая эффективная модель чата обязана совпадать с моделью этой команды, а
/// ожидающая смена модели закрывает автоматическое продолжение: сам пробуждающий
/// ввод не начинает смену модели и не подменяет тариф.
/// Выбор существующего именованного чата для входящего продолжения из другого
/// инструмента: профиль и модель берутся из привязки чата, намерение — из
/// последней принятой команды этого чата. Разовое согласие не переносится;
/// действующие права проверит шов политики при сохранении новой команды.
pub async fn continuation_target_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    context: &NamedValidationContext,
) -> Result<(AuthorizedGoChoice, AccountIntent), NamedError> {
    if owner_id.is_nil() || conversation_id.is_nil() {
        return Err(NamedError::Invalid("invalid continuation identity"));
    }
    let chat = chat_binding_in_tx(&mut *conn, conversation_id)
        .await?
        .ok_or(NamedError::ConversationNotFound)?;
    if chat.owner_id != owner_id {
        return Err(NamedError::ConversationMismatch);
    }
    let Some(launch) = go_declarations::load_launch_set_in_tx(
        &mut *conn,
        owner_id,
        chat.machine_id,
        context.connection_id,
        context.restore_generation,
        &chat.harness,
        &chat.account,
    )
    .await?
    else {
        return Err(NamedError::DeclarationMissing);
    };
    if launch.machine_id != chat.machine_id
        || launch.harness != chat.harness
        || launch.account != chat.account
        || launch.profile_id != chat.profile_id
        || launch.binding_revision != chat.current_binding_revision
    {
        return Err(NamedError::DeclarationChanged("chat_declaration"));
    }
    type ConversationRow = (Uuid, Uuid, String, String, Option<DateTime<Utc>>);
    let row: Option<ConversationRow> = sqlx::query_as(
        "select owner_id, machine_id, harness, model, trashed_at
           from conversations where id=$1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((conv_owner, conv_machine, conv_harness, model, trashed)) = row else {
        return Err(NamedError::ConversationNotFound);
    };
    if conv_owner != owner_id
        || conv_machine != chat.machine_id
        || conv_harness != chat.harness
        || trashed.is_some()
        || model.is_empty()
    {
        return Err(NamedError::ConversationMismatch);
    }
    let pricing = context
        .authority
        .resolve_price(&mut *conn, owner_id, &model)
        .await?;
    let choice = AuthorizedGoChoice::new(
        owner_id,
        chat.machine_id,
        chat.harness.clone(),
        chat.account.clone(),
        chat.profile_id,
        chat.current_binding_revision,
        launch.account_revision,
        launch.catalog_generation,
        model,
        pricing,
    );
    let intent = chat_intent_in_tx(&mut *conn, owner_id, conversation_id).await?;
    Ok((choice, intent))
}

/// Намерение чата: сохранённое при закреплении, иначе из последней принятой
/// команды политики. Вызов только под нужными блокировками вызывающего.
pub(crate) async fn chat_intent_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
) -> Result<AccountIntent, NamedError> {
    let stored: Option<(Option<String>, String)> = sqlx::query_as(
        "select intent, account from go_chat_bindings
          where conversation_id=$1 and owner_id=$2",
    )
    .bind(conversation_id)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((stored_intent, account)) = stored else {
        return Err(NamedError::ConversationNotFound);
    };
    if let Some(intent) = stored_intent.as_deref() {
        return match intent {
            "explicit" => Ok(AccountIntent::Explicit(account.clone())),
            "auto" => Ok(AccountIntent::Auto),
            _ => Err(NamedError::PolicyDenied("go_intent_missing")),
        };
    }
    let intent: Option<String> = sqlx::query_scalar(
        "select p.intent
           from go_command_policies p
           join commands c on c.id=p.command_id
           left join inputs i
             on i.command_id=c.id and i.conversation_id=p.conversation_id
          where p.owner_id=$1 and p.conversation_id=$2
            and (c.kind='go_start' or (c.kind='go_input' and i.state='accepted'))
          order by c.created_at desc, p.command_id desc
          limit 1",
    )
    .bind(owner_id)
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    match intent.as_deref() {
        Some("explicit") => Ok(AccountIntent::Explicit(account)),
        Some("auto") => Ok(AccountIntent::Auto),
        _ => Err(NamedError::PolicyDenied("go_intent_missing")),
    }
}

pub(crate) async fn continuation_choice_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    context: &NamedValidationContext,
) -> Result<
    (
        AuthorizedGoChoice,
        Option<crate::go_policy::NamedTurnContext>,
    ),
    NamedError,
> {
    if owner_id.is_nil() || conversation_id.is_nil() {
        return Err(NamedError::Invalid("invalid continuation identity"));
    }
    let chat = chat_binding_in_tx(&mut *conn, conversation_id)
        .await?
        .ok_or(NamedError::ConversationNotFound)?;
    if chat.owner_id != owner_id {
        return Err(NamedError::ConversationMismatch);
    }
    let Some(launch) = go_declarations::load_launch_set_in_tx(
        &mut *conn,
        owner_id,
        chat.machine_id,
        context.connection_id,
        context.restore_generation,
        &chat.harness,
        &chat.account,
    )
    .await?
    else {
        return Err(NamedError::DeclarationMissing);
    };
    if launch.machine_id != chat.machine_id
        || launch.harness != chat.harness
        || launch.account != chat.account
        || launch.profile_id != chat.profile_id
        || launch.binding_revision != chat.current_binding_revision
    {
        return Err(NamedError::DeclarationChanged("chat_declaration"));
    }
    let Some((execution_id, generation, _)) =
        crate::executions::live(&mut *conn, conversation_id).await?
    else {
        return Err(NamedError::NoLiveExecution);
    };
    let Some(execution_binding) = execution_binding_in_tx(&mut *conn, execution_id).await? else {
        return Err(NamedError::ImmutableConflict("execution_binding"));
    };
    if execution_binding.conversation_id != conversation_id
        || execution_binding.execution_generation != generation
        || execution_binding.machine_id != chat.machine_id
        || execution_binding.harness != chat.harness
        || execution_binding.account != chat.account
        || execution_binding.profile_id != chat.profile_id
        || execution_binding.binding_revision != chat.current_binding_revision
    {
        return Err(NamedError::ImmutableConflict("execution_binding"));
    }
    type ConversationState = (Uuid, Uuid, String, String, Value, Option<DateTime<Utc>>);
    let Some((conv_owner, conv_machine, conv_harness, effective_model, pending_settings, trashed)) =
        sqlx::query_as::<_, ConversationState>(
            "select owner_id, machine_id, harness, model, pending_settings, trashed_at
               from conversations where id=$1",
        )
        .bind(conversation_id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Err(NamedError::ConversationNotFound);
    };
    if conv_owner != owner_id
        || conv_machine != chat.machine_id
        || conv_harness != chat.harness
        || trashed.is_some()
    {
        return Err(NamedError::ConversationMismatch);
    }
    if pending_settings
        .get("model")
        .is_some_and(|value| !value.is_null())
    {
        return Err(NamedError::ImmutableConflict("pending_model"));
    }
    let candidate: Option<NamedCommandBinding> = sqlx::query_as(
        "select b.* from go_command_bindings b
           join commands c on c.id=b.command_id
           join inputs i on i.command_id=c.id
           join quota_turn_assignments a on a.turn_id=c.id
          where b.kind='go_input' and b.conversation_id=$1
            and b.execution_id=$2 and b.execution_generation=$3
            and c.kind='go_input' and c.conversation_id=$1
            and c.execution_id=$2 and c.execution_generation=$3
            and i.conversation_id=$1 and i.state='accepted'
            and a.owner_id=$4 and a.conversation_id=$1
            and a.harness=b.harness and a.subscription='opencode'
            and a.account=b.account and a.billing=b.pricing
            and a.state in ('active','completed','uncertain')
          order by i.input_seq desc, b.command_id desc
          limit 1",
    )
    .bind(conversation_id)
    .bind(execution_id)
    .bind(generation)
    .bind(owner_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(candidate) = candidate else {
        return Err(NamedError::DeclarationMissing);
    };
    if candidate.kind != "go_input"
        || candidate.conversation_id != conversation_id
        || candidate.machine_id != chat.machine_id
        || candidate.harness != chat.harness
        || candidate.account != chat.account
        || candidate.profile_id != chat.profile_id
        || candidate.binding_revision != chat.current_binding_revision
        || candidate.execution_id != Some(execution_id)
        || candidate.execution_generation != Some(generation)
    {
        return Err(NamedError::ImmutableConflict("effective_command"));
    }
    if effective_model != candidate.model {
        return Err(NamedError::DeclarationChanged("effective_model"));
    }
    let pricing = GoPricing::parse(&candidate.pricing)
        .ok_or(NamedError::Invalid("invalid continuation pricing"))?;
    let choice = AuthorizedGoChoice::new(
        owner_id,
        chat.machine_id,
        chat.harness,
        chat.account,
        chat.profile_id,
        chat.current_binding_revision,
        launch.account_revision,
        launch.catalog_generation,
        candidate.model,
        pricing,
    );
    let policy: Option<(Uuid, Uuid, String, String)> = sqlx::query_as(
        "select owner_id, conversation_id, actor, intent
           from go_command_policies where command_id=$1",
    )
    .bind(candidate.command_id)
    .fetch_optional(&mut *conn)
    .await?;
    let turn = policy.and_then(|(policy_owner, policy_conversation, actor, intent)| {
        (policy_owner == owner_id && policy_conversation == conversation_id).then(|| {
            Some(crate::go_policy::NamedTurnContext::internal_continuation(
                owner_id,
                crate::go_policy::NamedPolicyActor::parse(&actor)?,
                crate::go_policy::NamedPolicyIntent::parse(&intent)?,
                candidate.command_id,
            ))
        })?
    });
    Ok((choice, turn))
}

fn go_input_model_conflict(
    settings_model: Option<&str>,
    pending_model: Option<&str>,
    conv_model: &str,
    binding_model: &str,
) -> bool {
    if let Some(model) = settings_model {
        if model != binding_model {
            return true;
        }
        if pending_model.is_some() {
            if pending_model != Some(binding_model) {
                return true;
            }
        } else if conv_model != binding_model {
            return true;
        }
    } else if conv_model != binding_model {
        return true;
    }
    pending_model.is_some_and(|model| model != binding_model)
}

fn go_input_effort_conflict(
    settings_effort: Option<&str>,
    pending_effort: Option<&str>,
    conv_effort: &str,
) -> bool {
    match settings_effort {
        Some(effort) => {
            pending_effort != Some(effort) && !(pending_effort.is_none() && conv_effort == effort)
        }
        None => false,
    }
}

/// Снять доказанно невыданную устаревшую доставку после смены модели/усилия:
/// только свежий слот выдачи без захвата outbox и без начала передачи.
pub(crate) async fn settle_unissued_stale_named_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    let RunSlot::Dispatching { input_id, attempt } = queue.slot()? else {
        return Ok(());
    };
    let row: Option<(Uuid, Value, String, Option<Uuid>)> = sqlx::query_as(
        "select c.id, c.payload, b.model, c.execution_id
           from inputs i
           join commands c on c.id=i.command_id
           join go_command_bindings b on b.command_id=c.id
           join quota_turn_assignments a on a.turn_id=c.id
          where i.id=$1 and i.conversation_id=$2 and i.state='dispatched'
            and c.kind='go_input' and b.kind='go_input'
            and c.delivery_state='pending' and c.dispatch_attempt=$3
            and c.dispatch_claimed_at is null and c.last_status is null
            and a.state='assigned' and a.transmission_started_at is null
          for update of c, i, a",
    )
    .bind(input_id)
    .bind(conversation_id)
    .bind(attempt)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((command_id, payload, binding_model, execution_id)) = row else {
        return Ok(());
    };
    let (conv_model, conv_effort, pending_settings): (String, String, Value) =
        sqlx::query_as("select model, effort, pending_settings from conversations where id=$1")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    let settings_model = payload
        .pointer("/settings/model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty());
    let pending_model = pending_settings
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty());
    let settings_effort = payload
        .pointer("/settings/effort")
        .and_then(Value::as_str)
        .filter(|effort| !effort.is_empty());
    let pending_effort = pending_settings
        .get("effort")
        .and_then(Value::as_str)
        .filter(|effort| !effort.is_empty());
    let model_conflict = match settings_model {
        Some(model) if model == binding_model.as_str() => {
            pending_model.is_some_and(|pending| pending != binding_model.as_str())
                || (pending_model.is_none() && conv_model != binding_model)
        }
        Some(_) => false,
        None => pending_model.is_some_and(|model| model != binding_model),
    };
    let effort_conflict = go_input_effort_conflict(settings_effort, pending_effort, &conv_effort);
    if !model_conflict && !effort_conflict {
        return Ok(());
    }
    let rejected_settings = payload.get("settings").cloned();
    let rejected_settings_rev = payload.get("settings_rev").and_then(Value::as_i64);
    let updated_input = sqlx::query(
        "update inputs set state='rejected', reject_reason='source_revision_changed'
          where id=$1 and state='dispatched'",
    )
    .bind(input_id)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if updated_input != 1 {
        return Ok(());
    }
    let updated_command = sqlx::query(
        "update commands
            set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                last_status='rejected_before_transmission', last_status_rank=3,
                result=jsonb_build_object('reason','source_revision_changed'),
                dispatch_claimed_at=null
          where id=$1 and delivery_state='pending' and dispatch_attempt=$2
            and dispatch_claimed_at is null and last_status is null",
    )
    .bind(command_id)
    .bind(attempt)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if updated_command != 1 {
        return Err(sqlx::Error::Protocol(
            "unissued stale command changed".into(),
        ));
    }
    cancel_named_turn_for_command_in_tx(&mut *conn, command_id).await?;
    queue
        .save(&mut *conn, &RunSlot::Free, execution_id, correlation_id)
        .await?;
    if let Some(settings) = rejected_settings {
        reconcile_rejected_named_settings_in_tx(
            conn,
            conversation_id,
            &settings,
            rejected_settings_rev,
        )
        .await?;
    }
    crate::events::append(
        conn,
        crate::events::NewEvent {
            scope: crate::events::Scope::Conversation {
                id: conversation_id,
            },
            kind: "input_state_changed",
            conversation_id: Some(conversation_id),
            execution_id,
            payload: json!({
                "input_id": input_id,
                "state": "rejected",
                "cause": "rejected_before_transmission",
                "reason": "source_revision_changed",
            }),
            correlation_id,
        },
    )
    .await?;
    Ok(())
}

fn choice_from_command(
    owner_id: Uuid,
    binding: &NamedCommandBinding,
) -> Result<AuthorizedGoChoice, NamedError> {
    let pricing =
        GoPricing::parse(&binding.pricing).ok_or(NamedError::Invalid("invalid binding pricing"))?;
    Ok(AuthorizedGoChoice::new(
        owner_id,
        binding.machine_id,
        binding.harness.clone(),
        binding.account.clone(),
        binding.profile_id,
        binding.binding_revision,
        binding.account_revision,
        binding.catalog_generation,
        binding.model.clone(),
        pricing,
    ))
}

pub(crate) async fn reject_queued_named_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    conversation_id: Uuid,
    input_id: Uuid,
    command_id: Uuid,
    reason: &'static str,
    correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    let rejected_payload: Option<Value> =
        sqlx::query_scalar("select payload from commands where id=$1")
            .bind(command_id)
            .fetch_optional(&mut *conn)
            .await?;
    let rejected_settings = rejected_payload
        .as_ref()
        .and_then(|payload| payload.get("settings").cloned());
    let rejected_settings_rev = rejected_payload
        .as_ref()
        .and_then(|payload| payload.get("settings_rev"))
        .and_then(Value::as_i64);
    sqlx::query(
        "update inputs set state='rejected', reject_reason=$2 where id=$1
           and state='queued'",
    )
    .bind(input_id)
    .bind(reason)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "update commands set delivery_state='completed', completed_at=coalesce(completed_at, now()),
                last_status='rejected_before_transmission', last_status_rank=3,
                result=jsonb_build_object('reason',$2::text), dispatch_claimed_at=null
          where id=$1 and delivery_state<>'completed'",
    )
    .bind(command_id)
    .bind(reason)
    .execute(&mut *conn)
    .await?;
    cancel_named_turn_for_command_in_tx(&mut *conn, command_id).await?;
    if let Some(settings) = rejected_settings {
        reconcile_rejected_named_settings_in_tx(
            conn,
            conversation_id,
            &settings,
            rejected_settings_rev,
        )
        .await?;
    }
    crate::events::append(
        conn,
        crate::events::NewEvent {
            scope: crate::events::Scope::Conversation {
                id: conversation_id,
            },
            kind: "input_state_changed",
            conversation_id: Some(conversation_id),
            execution_id: None,
            payload: json!({
                "input_id": input_id,
                "state": "rejected",
                "cause": "rejected_before_transmission",
                "reason": reason,
            }),
            correlation_id,
        },
    )
    .await?;
    let _ = owner_id;
    Ok(())
}

pub(crate) async fn dispatch_named_next_in_tx(
    conn: &mut PgConnection,
    conversation_id: Uuid,
    gate: GateInputs,
    context: Option<&NamedValidationContext>,
    correlation_id: Uuid,
) -> Result<Option<DispatchOutcome>, sqlx::Error> {
    if !is_named_conversation_in_tx(&mut *conn, conversation_id).await? {
        return Ok(None);
    }
    let Some(context) = context else {
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::NamedBinding("source_unavailable"),
        ])));
    };
    // Порядок замков: владелец, машина, пара провайдера, затем очередь. Факты
    // после ожиданий читаются заново под этими замками.
    let (conv_owner, conv_machine): (Uuid, Uuid) =
        sqlx::query_as("select owner_id, machine_id from conversations where id=$1")
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(|| sqlx::Error::Protocol("named conversation missing".into()))?;
    crate::conversations::lock_owner(&mut *conn, conv_owner).await?;
    let machine_row: Option<Uuid> =
        sqlx::query_scalar("select id from machines where id=$1 and owner_id=$2 for no key update")
            .bind(conv_machine)
            .bind(conv_owner)
            .fetch_optional(&mut *conn)
            .await?;
    if machine_row.is_none() {
        return Err(sqlx::Error::Protocol("named machine missing".into()));
    }
    if let Some(chat) = chat_binding_in_tx(&mut *conn, conversation_id).await? {
        if chat.owner_id != conv_owner || chat.machine_id != conv_machine {
            return Err(sqlx::Error::Protocol("named chat binding mismatch".into()));
        }
        crate::go_usage::lock_poll_pair_in_tx(&mut *conn, chat.owner_id, &chat.account).await?;
    }
    let mut queue: LockedQueue =
        sqlx::query_as("select * from queue_state where conversation_id=$1 for update")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    if crate::guarded_copy::is_guarded_in_tx(&mut *conn, conversation_id).await? {
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::GuardedCopy,
        ])));
    }
    if queue.closed {
        return Ok(Some(DispatchOutcome::Blocked(vec![BlockReason::Closed])));
    }
    if !queue.pause_reasons.0.is_empty() {
        return Ok(Some(DispatchOutcome::Blocked(vec![BlockReason::Paused(
            queue.pause_reasons.0.clone(),
        )])));
    }
    if !queue.hold_reasons.0.is_empty() {
        return Ok(Some(DispatchOutcome::Blocked(vec![BlockReason::Held(
            queue.hold_reasons.0.clone(),
        )])));
    }
    let slot = queue.slot()?;
    if slot != RunSlot::Free {
        return Ok(Some(DispatchOutcome::Blocked(vec![BlockReason::SlotBusy])));
    }
    let Some((live_id, live_gen, crate::model::ExecutionState::Running)) =
        crate::executions::live(&mut *conn, conversation_id).await?
    else {
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::NoLiveRunningExecution,
        ])));
    };
    if !gate.machine_available {
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::MachineUnavailable,
        ])));
    }
    if !gate.machine_reconciled {
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::MachineNotReconciled,
        ])));
    }
    let head: Option<(Uuid, Uuid)> = sqlx::query_as(
        "select id, command_id from inputs
          where conversation_id=$1 and state='queued' and quota_wake_revoked_at is null
          order by input_seq limit 1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((input_id, command_id)) = head else {
        return Ok(Some(DispatchOutcome::Empty));
    };
    if sqlx::query_scalar::<_, bool>(
        "select exists(select 1 from commands
           where kind in ('steer_input','go_steer') and target_command_id=$1
             and delivery_state<>'completed')",
    )
    .bind(command_id)
    .fetch_one(&mut *conn)
    .await?
    {
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::SteerInFlight { input_id },
        ])));
    }
    if !gate
        .session_capabilities
        .iter()
        .any(|capability| capability == crate::session::CAPABILITY_GO_EXECUTION_V1)
    {
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::CapabilityMissing { input_id },
        ])));
    }
    let Some(binding) = command_binding_in_tx(&mut *conn, command_id).await? else {
        reject_queued_named_in_tx(
            &mut *conn,
            Uuid::nil(),
            conversation_id,
            input_id,
            command_id,
            "named_binding_missing",
            correlation_id,
        )
        .await?;
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::NamedBinding("command_not_named"),
        ])));
    };
    if binding.kind != "go_input"
        || binding.conversation_id != conversation_id
        || binding.machine_id == Uuid::nil()
    {
        reject_queued_named_in_tx(
            &mut *conn,
            Uuid::nil(),
            conversation_id,
            input_id,
            command_id,
            "named_binding_missing",
            correlation_id,
        )
        .await?;
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::NamedBinding("command_not_named"),
        ])));
    }
    let chat = chat_binding_in_tx(&mut *conn, conversation_id)
        .await?
        .ok_or_else(|| sqlx::Error::Protocol("named chat binding disappeared".into()))?;
    let command: Option<CommandStateRow> = sqlx::query_as(
        "select kind, dispatch_attempt, delivery_state, execution_id,
                    execution_generation, last_status, payload
               from commands where id=$1 and conversation_id=$2",
    )
    .bind(command_id)
    .bind(conversation_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((
        kind,
        _old_attempt,
        _delivery_state,
        command_execution,
        command_generation,
        last_status,
        payload,
    )) = command
    else {
        return Ok(Some(DispatchOutcome::Empty));
    };
    if kind != "go_input" {
        reject_queued_named_in_tx(
            &mut *conn,
            chat.owner_id,
            conversation_id,
            input_id,
            command_id,
            "named_binding_missing",
            correlation_id,
        )
        .await?;
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::NamedBinding("command_not_named"),
        ])));
    }
    let Some(choice) = choice_from_command(chat.owner_id, &binding).ok() else {
        reject_queued_named_in_tx(
            &mut *conn,
            chat.owner_id,
            conversation_id,
            input_id,
            command_id,
            "immutable_assignment_conflict",
            correlation_id,
        )
        .await?;
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::NamedBinding("immutable_conflict"),
        ])));
    };
    let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    let (conv_model, conv_effort, pending_settings): (String, String, Value) =
        sqlx::query_as("select model, effort, pending_settings from conversations where id=$1")
            .bind(conversation_id)
            .fetch_one(&mut *conn)
            .await?;
    let settings_model = payload
        .get("settings")
        .and_then(|settings| settings.get("model"))
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty());
    let pending_model = pending_settings
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty());
    if go_input_model_conflict(settings_model, pending_model, &conv_model, &choice.model) {
        reject_queued_named_in_tx(
            &mut *conn,
            chat.owner_id,
            conversation_id,
            input_id,
            command_id,
            "source_revision_changed",
            correlation_id,
        )
        .await?;
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::NamedBinding("declaration_changed"),
        ])));
    }
    let settings_effort = payload
        .get("settings")
        .and_then(|settings| settings.get("effort"))
        .and_then(Value::as_str)
        .filter(|effort| !effort.is_empty());
    let pending_effort = pending_settings
        .get("effort")
        .and_then(Value::as_str)
        .filter(|effort| !effort.is_empty());
    if go_input_effort_conflict(settings_effort, pending_effort, &conv_effort) {
        reject_queued_named_in_tx(
            &mut *conn,
            chat.owner_id,
            conversation_id,
            input_id,
            command_id,
            "source_revision_changed",
            correlation_id,
        )
        .await?;
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::NamedBinding("declaration_changed"),
        ])));
    }
    let target_effort = settings_effort.unwrap_or(conv_effort.as_str()).to_owned();
    match validate_effort_in_tx(&mut *conn, &choice, &target_effort, context).await {
        Ok(()) => {}
        Err(NamedError::Db(error)) => return Err(error),
        Err(NamedError::DeclarationMissing) => {
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("declaration_unavailable"),
            ])));
        }
        Err(_) => {
            reject_queued_named_in_tx(
                &mut *conn,
                chat.owner_id,
                conversation_id,
                input_id,
                command_id,
                "source_revision_changed",
                correlation_id,
            )
            .await?;
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("declaration_changed"),
            ])));
        }
    }
    let persisted_turn =
        crate::go_policy::load_command_turn_context_in_tx(&mut *conn, command_id).await?;
    let admission = if persisted_turn.is_some() {
        ChoiceAdmission::Handoff {
            command_id,
            execution_id: live_id,
        }
    } else {
        ChoiceAdmission::Existing
    };
    let effective_context = match persisted_turn {
        Some(turn) => context.clone().with_turn(Some(turn)),
        None => context.clone(),
    };
    let forecast = match validate_choice_for_admission_in_tx(
        &mut *conn,
        &choice,
        now,
        &effective_context,
        admission,
    )
    .await
    {
        Ok(forecast) => {
            if let Err(error) =
                recheck_policy_in_tx(&mut *conn, conversation_id, &choice, &effective_context).await
            {
                match error {
                    NamedError::Db(error) => return Err(error),
                    NamedError::PolicyDenied(_) => {
                        reject_queued_named_in_tx(
                            &mut *conn,
                            chat.owner_id,
                            conversation_id,
                            input_id,
                            command_id,
                            "policy_refused",
                            correlation_id,
                        )
                        .await?;
                        return Ok(Some(DispatchOutcome::Blocked(vec![
                            BlockReason::NamedBinding("policy_refused"),
                        ])));
                    }
                    _ => {
                        return Ok(Some(DispatchOutcome::Blocked(vec![
                            BlockReason::NamedBinding("policy_refused"),
                        ])));
                    }
                }
            }
            forecast
        }
        Err(NamedError::DeclarationMissing) => {
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("declaration_unavailable"),
            ])));
        }
        Err(
            NamedError::DeclarationChanged(_)
            | NamedError::ModelNotDeclared
            | NamedError::PricingMismatch,
        ) => {
            reject_queued_named_in_tx(
                &mut *conn,
                chat.owner_id,
                conversation_id,
                input_id,
                command_id,
                "source_revision_changed",
                correlation_id,
            )
            .await?;
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("declaration_changed"),
            ])));
        }
        Err(NamedError::QuotaUnavailable(_)) => {
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("quota_unavailable"),
            ])));
        }
        Err(NamedError::FreeBlocked) => {
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("free_blocked"),
            ])));
        }
        Err(NamedError::PairNotNamed) => {
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("pair_not_named"),
            ])));
        }
        Err(NamedError::PairConflict(_)) => {
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("pair_conflict"),
            ])));
        }
        Err(NamedError::PricingUnavailable) => {
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("pricing_unavailable"),
            ])));
        }
        Err(NamedError::PolicyDenied(_)) => {
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("policy_refused"),
            ])));
        }
        Err(NamedError::Db(error)) => return Err(error),
        Err(_) => {
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("binding_refused"),
            ])));
        }
    };
    let Some(execution_binding) = execution_binding_in_tx(&mut *conn, live_id).await? else {
        reject_queued_named_in_tx(
            &mut *conn,
            chat.owner_id,
            conversation_id,
            input_id,
            command_id,
            "named_binding_missing",
            correlation_id,
        )
        .await?;
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::NamedBinding("command_not_named"),
        ])));
    };
    if execution_binding.conversation_id != conversation_id
        || execution_binding.execution_generation != live_gen
        || execution_binding.machine_id != choice.machine_id
        || execution_binding.harness != choice.harness
        || execution_binding.account != choice.account
        || execution_binding.profile_id != choice.profile_id
        || execution_binding.binding_revision != choice.binding_revision
    {
        reject_queued_named_in_tx(
            &mut *conn,
            chat.owner_id,
            conversation_id,
            input_id,
            command_id,
            "immutable_assignment_conflict",
            correlation_id,
        )
        .await?;
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::NamedBinding("immutable_conflict"),
        ])));
    }
    if let Some(previous_execution) = binding.execution_id
        && (previous_execution != live_id
            || binding.execution_generation != Some(live_gen)
            || command_execution.is_some_and(|execution| execution != live_id)
            || command_generation.is_some_and(|generation| generation != live_gen)
            || matches!(
                last_status.as_deref(),
                Some("transmission_started" | "accepted" | "acceptance_undetermined")
            ))
    {
        reject_queued_named_in_tx(
            &mut *conn,
            chat.owner_id,
            conversation_id,
            input_id,
            command_id,
            "immutable_assignment_conflict",
            correlation_id,
        )
        .await?;
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::NamedBinding("immutable_conflict"),
        ])));
    }
    let first_binding_target = binding.execution_id.is_none();
    let pair = QuotaPair::new(GO_SUBSCRIPTION, &chat.account)
        .map_err(|_| sqlx::Error::Protocol("invalid named pair".into()))?;
    let registration = TurnRegistration {
        turn_id: command_id,
        owner_id: chat.owner_id,
        conversation_id,
        harness: chat.harness.clone(),
        pair,
        billing: match choice.pricing {
            GoPricing::Paid => TurnBilling::Paid,
            GoPricing::Free => TurnBilling::Free,
        },
    };
    match quota_turns::register_turn_assignment_in_tx(&mut *conn, &registration, now).await {
        Ok(TurnRegistrationOutcome::Created(assignment))
            if assignment.state == TurnState::Assigned => {}
        Ok(TurnRegistrationOutcome::Replayed(assignment))
            if assignment.state == TurnState::Assigned => {}
        Ok(_) => {
            reject_queued_named_in_tx(
                &mut *conn,
                chat.owner_id,
                conversation_id,
                input_id,
                command_id,
                "immutable_assignment_conflict",
                correlation_id,
            )
            .await?;
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("immutable_conflict"),
            ])));
        }
        Err(TurnAssignmentError::NotNamed) => {
            reject_queued_named_in_tx(
                &mut *conn,
                chat.owner_id,
                conversation_id,
                input_id,
                command_id,
                "pair_not_named",
                correlation_id,
            )
            .await?;
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("pair_not_named"),
            ])));
        }
        Err(TurnAssignmentError::Conflict) => {
            reject_queued_named_in_tx(
                &mut *conn,
                chat.owner_id,
                conversation_id,
                input_id,
                command_id,
                "immutable_assignment_conflict",
                correlation_id,
            )
            .await?;
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("immutable_conflict"),
            ])));
        }
        Err(TurnAssignmentError::Db(error)) => return Err(error),
        Err(_) => {
            reject_queued_named_in_tx(
                &mut *conn,
                chat.owner_id,
                conversation_id,
                input_id,
                command_id,
                "immutable_assignment_conflict",
                correlation_id,
            )
            .await?;
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("immutable_conflict"),
            ])));
        }
    }
    if matches!(forecast, Forecast::Defer) {
        return Ok(Some(DispatchOutcome::Blocked(vec![
            BlockReason::NamedBinding("score_not_positive"),
        ])));
    }
    // После повторного захвата отметка Full/Closed предыдущей попытки
    // не доказывает её невыход. Убираем её до очистки самого захвата.
    let (attempt, machine_id): (i32, Uuid) = sqlx::query_as(
        "update commands
            set delivery_state='pending', dispatch_attempt=dispatch_attempt+1,
                proven_unsent_through=case when $4 and dispatch_claimed_at is not null and dispatch_attempt>0
                    then least(proven_unsent_through,dispatch_attempt-1) else proven_unsent_through end,
                execution_id=coalesce(execution_id,$2),
                execution_generation=coalesce(execution_generation,$3),
                last_status=null, last_status_rank=0, result=null, stored_at=null,
                machine_stored_at_ms=null, completed_at=null, dispatch_claimed_at=null
          where id=$1 and kind='go_input'
          returning dispatch_attempt, machine_id",
    )
    .bind(command_id)
    .bind(live_id)
    .bind(live_gen)
    .bind(choice.pricing==GoPricing::Paid && effective_context.turn.as_ref().is_some_and(|turn|turn.intent==crate::go_policy::NamedPolicyIntent::Auto))
    .fetch_one(&mut *conn)
    .await?;
    if first_binding_target {
        let changed = sqlx::query(
            "update go_command_bindings
                set execution_id=$2, execution_generation=$3
              where command_id=$1 and execution_id is null and execution_generation is null",
        )
        .bind(command_id)
        .bind(live_id)
        .bind(live_gen)
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if changed != 1 {
            reject_queued_named_in_tx(
                &mut *conn,
                chat.owner_id,
                conversation_id,
                input_id,
                command_id,
                "immutable_assignment_conflict",
                correlation_id,
            )
            .await?;
            return Ok(Some(DispatchOutcome::Blocked(vec![
                BlockReason::NamedBinding("immutable_conflict"),
            ])));
        }
    }
    queue
        .save(
            &mut *conn,
            &RunSlot::Dispatching { input_id, attempt },
            Some(live_id),
            correlation_id,
        )
        .await?;
    sqlx::query("update inputs set state='dispatched' where id=$1 and state='queued'")
        .bind(input_id)
        .execute(&mut *conn)
        .await?;
    crate::events::append(
        &mut *conn,
        crate::events::NewEvent {
            scope: crate::events::Scope::Conversation {
                id: conversation_id,
            },
            kind: "input_state_changed",
            conversation_id: Some(conversation_id),
            execution_id: Some(live_id),
            payload: json!({
                "input_id": input_id,
                "state": "dispatched",
                "attempt": attempt,
            }),
            correlation_id,
        },
    )
    .await?;
    sqlx::query("select pg_notify('canterlot_outbox', $1::text)")
        .bind(machine_id.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(Some(DispatchOutcome::Dispatched {
        input_id,
        command_id,
        attempt,
        machine_id,
        execution_id: live_id,
        generation: live_gen,
    }))
}

/// Пара именованной команды (владелец и аккаунт) по неизменяемой привязке; без
/// захвата блокировок, чтобы вызывающий мог взять пару до очереди и строки
/// команды.
pub(crate) async fn named_pair_for_command_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<Option<(Uuid, String)>, sqlx::Error> {
    let row: Option<(String, Uuid, String)> = sqlx::query_as(
        "select b.kind, c.owner_id, b.account
           from go_command_bindings b
           join conversations c on c.id=b.conversation_id
          where b.command_id=$1",
    )
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.and_then(|(kind, owner_id, account)| {
        is_named_command_kind(&kind).then_some((owner_id, account))
    }))
}

/// Взять пару именованной команды до очереди: выдача, квитанции и отмена идут
/// одним порядком пара → очередь → строка команды.
pub(crate) async fn prelock_named_pair_for_command_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<(), sqlx::Error> {
    if let Some((owner_id, account)) = named_pair_for_command_in_tx(&mut *conn, command_id).await? {
        crate::go_usage::lock_poll_pair_in_tx(&mut *conn, owner_id, &account).await?;
    }
    Ok(())
}

/// Квитанция вливанию пару не блокирует: у `go_steer` нет собственного хода, а
/// очередь может быть уже взята вызывающим. Поэтому здесь пару берём только для
/// `go_input`, чьи переходы хода читают факты пары.
pub(crate) async fn prelock_named_input_pair_for_command_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<(), sqlx::Error> {
    let row: Option<(String, Uuid, String)> = sqlx::query_as(
        "select b.kind, c.owner_id, b.account
           from go_command_bindings b
           join conversations c on c.id=b.conversation_id
          where b.command_id=$1 and b.kind='go_input'",
    )
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((_, owner_id, account)) = row {
        crate::go_usage::lock_poll_pair_in_tx(&mut *conn, owner_id, &account).await?;
    }
    Ok(())
}

pub(crate) async fn prelock_named_pair_for_input_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    input_id: Uuid,
) -> Result<(), sqlx::Error> {
    let command: Option<Uuid> =
        sqlx::query_scalar("select command_id from inputs where id=$1 and owner_id=$2")
            .bind(input_id)
            .bind(owner_id)
            .fetch_optional(&mut *conn)
            .await?;
    if let Some(command_id) = command {
        prelock_named_pair_for_command_in_tx(&mut *conn, command_id).await?;
    }
    Ok(())
}

fn turn_sqlx(error: TurnAssignmentError) -> sqlx::Error {
    match error {
        TurnAssignmentError::Db(error) => error,
        _ => sqlx::Error::Protocol("named turn transition failed".into()),
    }
}

async fn require_turn_assignment_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    command_id: Uuid,
) -> Result<quota_turns::TurnAssignment, sqlx::Error> {
    quota_turns::turn_assignment_in_tx(&mut *conn, owner_id, command_id)
        .await
        .map_err(turn_sqlx)?
        .ok_or_else(|| sqlx::Error::Protocol("named turn assignment missing".into()))
}

async fn mark_transmission_started_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    command_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let transition =
        quota_turns::mark_turn_transmission_started_in_tx(&mut *conn, owner_id, command_id, now)
            .await
            .map_err(turn_sqlx)?;
    match transition.assignment().state {
        TurnState::Active | TurnState::Uncertain => Ok(()),
        _ => Err(sqlx::Error::Protocol(
            "named turn transmission conflicts with state".into(),
        )),
    }
}

async fn mark_uncertain_in_tx(
    conn: &mut PgConnection,
    owner_id: Uuid,
    command_id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let transition = quota_turns::mark_turn_uncertain_in_tx(&mut *conn, owner_id, command_id, now)
        .await
        .map_err(turn_sqlx)?;
    match transition.assignment().state {
        TurnState::Uncertain => Ok(()),
        _ => Err(sqlx::Error::Protocol(
            "named turn uncertainty conflicts with state".into(),
        )),
    }
}

pub(crate) async fn cancel_named_turn_for_command_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
) -> Result<(), sqlx::Error> {
    let Some(binding) = command_binding_in_tx(&mut *conn, command_id).await? else {
        return Ok(());
    };
    if binding.kind != "go_input" {
        return Ok(());
    }
    let owner_id: Uuid = sqlx::query_scalar("select owner_id from conversations where id=$1")
        .bind(binding.conversation_id)
        .fetch_one(&mut *conn)
        .await?;
    if quota_turns::turn_assignment_in_tx(&mut *conn, owner_id, command_id)
        .await
        .map_err(turn_sqlx)?
        .is_none()
    {
        return Ok(());
    }
    let transition = quota_turns::cancel_turn_before_transmission_in_tx(
        &mut *conn,
        owner_id,
        command_id,
        Utc::now(),
    )
    .await
    .map_err(turn_sqlx)?;
    match transition.assignment().state {
        TurnState::Cancelled => Ok(()),
        _ => Err(sqlx::Error::Protocol(
            "named turn cancellation conflicts with transmission".into(),
        )),
    }
}

pub(crate) async fn on_input_receipt_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    command_kind: &str,
    receipt: &crate::delivery::receipts::InputReceipt,
    input_state: InputState,
    _correlation_id: Uuid,
) -> Result<(), sqlx::Error> {
    if !matches!(command_kind, "go_input" | "go_steer") {
        return Ok(());
    }
    let Some(binding) = command_binding_in_tx(&mut *conn, command_id).await? else {
        return Err(sqlx::Error::Protocol(
            "named command binding missing".into(),
        ));
    };
    if command_kind == "go_steer" {
        if binding.kind != "go_steer" {
            return Err(sqlx::Error::Protocol("named steer binding mismatch".into()));
        }
        // Неудачное или неясное вливание не тратит отдельный ход: ввод остаётся в
        // очереди или ждёт владельца, а его резерв сохраняется. Только принятое
        // вливание вливает текст в чужой учтённый ход и снимает этот резерв.
        if !matches!(input_state, InputState::Accepted) {
            return Ok(());
        }
        let target: Option<Option<Uuid>> = sqlx::query_scalar(
            "select target_command_id from commands
              where id=$1 and kind='go_steer' and conversation_id=$2",
        )
        .bind(command_id)
        .bind(binding.conversation_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(Some(target_command)) = target else {
            return Err(sqlx::Error::Protocol("named steer target missing".into()));
        };
        let Some(target_binding) = command_binding_in_tx(&mut *conn, target_command).await? else {
            return Err(sqlx::Error::Protocol(
                "named steer target binding missing".into(),
            ));
        };
        if target_binding.kind != "go_input"
            || target_binding.conversation_id != binding.conversation_id
            || target_binding.machine_id != binding.machine_id
        {
            return Err(sqlx::Error::Protocol("named steer target mismatch".into()));
        }
        let owner_id: Uuid = sqlx::query_scalar("select owner_id from conversations where id=$1")
            .bind(binding.conversation_id)
            .fetch_one(&mut *conn)
            .await?;
        if quota_turns::turn_assignment_in_tx(&mut *conn, owner_id, target_command)
            .await
            .map_err(turn_sqlx)?
            .is_none()
        {
            return Ok(());
        }
        let transition = quota_turns::cancel_turn_before_transmission_in_tx(
            &mut *conn,
            owner_id,
            target_command,
            Utc::now(),
        )
        .await
        .map_err(turn_sqlx)?;
        return match transition.assignment().state {
            TurnState::Cancelled => Ok(()),
            _ => Err(sqlx::Error::Protocol(
                "named steer reservation conflicts with state".into(),
            )),
        };
    }
    if binding.kind != "go_input" {
        return Ok(());
    }
    let owner_id: Uuid = sqlx::query_scalar("select owner_id from conversations where id=$1")
        .bind(binding.conversation_id)
        .fetch_one(&mut *conn)
        .await?;
    // Назначение создаётся только в транзакции настоящей выдачи. Поздняя
    // квитанция не восстанавливает пропавшую строку и не угадывает пару.
    let assignment = require_turn_assignment_in_tx(&mut *conn, owner_id, command_id).await?;
    let now = Utc::now();
    match input_state {
        InputState::Queued | InputState::OnMachine | InputState::Dispatched => Ok(()),
        InputState::Accepted | InputState::Transmitting => {
            mark_transmission_started_in_tx(&mut *conn, owner_id, command_id, now).await
        }
        InputState::AcceptanceUnconfirmed => {
            mark_uncertain_in_tx(&mut *conn, owner_id, command_id, now).await
        }
        InputState::Cancelled | InputState::Rejected => match receipt {
            crate::delivery::receipts::InputReceipt::ExplicitRejection { .. } => {
                match assignment.state {
                    TurnState::Assigned => {
                        cancel_named_turn_for_command_in_tx(&mut *conn, command_id).await
                    }
                    TurnState::Active | TurnState::Uncertain => {
                        mark_uncertain_in_tx(&mut *conn, owner_id, command_id, now).await
                    }
                    _ => Err(sqlx::Error::Protocol(
                        "named turn rejection conflicts with state".into(),
                    )),
                }
            }
            crate::delivery::receipts::InputReceipt::RejectedBeforeTransmission { .. }
            | crate::delivery::receipts::InputReceipt::CancelWon
            | crate::delivery::receipts::InputReceipt::Withdrawn
            | crate::delivery::receipts::InputReceipt::DispatchDeferred { .. }
            | crate::delivery::receipts::InputReceipt::DispatchBlocked { .. } => {
                cancel_named_turn_for_command_in_tx(&mut *conn, command_id).await
            }
            _ => Err(sqlx::Error::Protocol(
                "named turn receipt conflicts with cancellation".into(),
            )),
        },
    }?;
    if input_state == InputState::Rejected {
        let rejected_payload: Option<Value> =
            sqlx::query_scalar("select payload from commands where id=$1")
                .bind(command_id)
                .fetch_optional(&mut *conn)
                .await?;
        let rejected_settings = rejected_payload
            .as_ref()
            .and_then(|payload| payload.get("settings").cloned());
        let rejected_settings_rev = rejected_payload
            .as_ref()
            .and_then(|payload| payload.get("settings_rev"))
            .and_then(Value::as_i64);
        if let Some(settings) = rejected_settings {
            reconcile_rejected_named_settings_in_tx(
                &mut *conn,
                binding.conversation_id,
                &settings,
                rejected_settings_rev,
            )
            .await?;
        }
    }
    Ok(())
}

pub(crate) async fn verify_command_binding_in_tx(
    conn: &mut PgConnection,
    command_id: Uuid,
    kind: &str,
    payload: &Value,
    context: &NamedValidationContext,
    unclaimed: bool,
) -> Result<Option<Forecast>, sqlx::Error> {
    let Some(binding) = command_binding_in_tx(&mut *conn, command_id).await? else {
        return Ok(None);
    };
    if binding.kind != kind {
        return Ok(None);
    }
    let Some(expected) =
        proto_binding_from_value(payload.get("go_binding").unwrap_or(&Value::Null))
    else {
        return Ok(None);
    };
    let Some(actual) = proto_binding_from_value(&json!({
        "account": binding.account,
        "profile_id": binding.profile_id.to_string(),
        "binding_revision": binding.binding_revision.to_string(),
        "harness": binding.harness,
        "model": binding.model,
        "pricing": binding.pricing,
    })) else {
        return Ok(None);
    };
    if expected != actual {
        return Ok(None);
    }
    type CommandRowCheck = (
        String,
        Uuid,
        Uuid,
        Option<Uuid>,
        Option<i64>,
        Option<Uuid>,
        i32,
    );
    let Some((
        command_kind,
        command_machine,
        conversation_id,
        command_execution,
        command_generation,
        target_command,
        command_attempt,
    )) = sqlx::query_as::<_, CommandRowCheck>(
        "select kind, machine_id, conversation_id, execution_id, execution_generation,
                target_command_id, dispatch_attempt
           from commands where id=$1",
    )
    .bind(command_id)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(None);
    };
    if command_kind != kind
        || command_machine != binding.machine_id
        || conversation_id != binding.conversation_id
    {
        return Ok(None);
    }
    let Some(chat) = chat_binding_in_tx(&mut *conn, conversation_id).await? else {
        return Ok(None);
    };
    if chat.machine_id != binding.machine_id
        || chat.harness != binding.harness
        || chat.account != binding.account
        || chat.profile_id != binding.profile_id
        || chat.current_binding_revision != binding.binding_revision
    {
        return Ok(None);
    }
    let Ok(choice) = choice_from_command(chat.owner_id, &binding) else {
        return Ok(None);
    };
    let now: DateTime<Utc> = sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(&mut *conn)
        .await?;
    let persisted_turn =
        crate::go_policy::load_command_turn_context_in_tx(&mut *conn, command_id).await?;
    let admission = match (kind, command_execution) {
        ("go_input", Some(execution_id)) if unclaimed && persisted_turn.is_some() => {
            ChoiceAdmission::Handoff {
                command_id,
                execution_id,
            }
        }
        _ => ChoiceAdmission::Existing,
    };
    let effective_context = match persisted_turn {
        Some(turn) => context.clone().with_turn(Some(turn)),
        None => context.clone(),
    };
    let forecast = match validate_choice_for_admission_in_tx(
        &mut *conn,
        &choice,
        now,
        &effective_context,
        admission,
    )
    .await
    {
        Ok(forecast) => forecast,
        Err(NamedError::Db(error)) => return Err(error),
        Err(_) => return Ok(None),
    };
    match recheck_policy_in_tx(&mut *conn, conversation_id, &choice, &effective_context).await {
        Ok(()) => {}
        Err(NamedError::Db(error)) => return Err(error),
        Err(_) => return Ok(None),
    }
    let Some((conv_owner, conv_machine, conv_harness, conv_model, pending_settings, conv_effort)) =
        sqlx::query_as::<_, (Uuid, Uuid, String, String, Value, String)>(
            "select owner_id, machine_id, harness, model, pending_settings, effort
           from conversations where id=$1 and trashed_at is null",
        )
        .bind(conversation_id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(None);
    };
    if conv_owner != choice.owner_id
        || conv_machine != binding.machine_id
        || conv_harness != binding.harness
    {
        return Ok(None);
    }
    let (Some(execution_id), Some(generation)) = (command_execution, command_generation) else {
        return Ok(None);
    };
    if binding.execution_id != Some(execution_id)
        || binding.execution_generation != Some(generation)
    {
        return Ok(None);
    }
    let Some(execution) = execution_binding_in_tx(&mut *conn, execution_id).await? else {
        return Ok(None);
    };
    if execution.conversation_id != conversation_id
        || execution.execution_generation != generation
        || execution.machine_id != binding.machine_id
        || execution.harness != binding.harness
        || execution.account != binding.account
        || execution.profile_id != binding.profile_id
        || execution.binding_revision != binding.binding_revision
    {
        return Ok(None);
    }
    let settings_model = payload
        .get("settings")
        .and_then(|settings| settings.get("model"))
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty());
    let pending_model = pending_settings
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty());
    let settings_effort = payload
        .get("settings")
        .and_then(|settings| settings.get("effort"))
        .and_then(Value::as_str)
        .filter(|effort| !effort.is_empty());
    let pending_effort = pending_settings
        .get("effort")
        .and_then(Value::as_str)
        .filter(|effort| !effort.is_empty());
    if go_input_effort_conflict(settings_effort, pending_effort, &conv_effort) {
        return Ok(None);
    }
    let target_effort = match (kind, settings_effort) {
        ("go_input", Some(effort)) => effort,
        _ => conv_effort.as_str(),
    };
    match validate_effort_in_tx(&mut *conn, &choice, target_effort, context).await {
        Ok(()) => {}
        Err(NamedError::Db(error)) => return Err(error),
        Err(_) => return Ok(None),
    }
    match kind {
        "go_start" => {
            if execution.account_revision != binding.account_revision
                || execution.catalog_generation != binding.catalog_generation
                || execution.model != binding.model
                || execution.pricing != binding.pricing
                || conv_model != binding.model
                || payload.get("model").and_then(Value::as_str) != Some(binding.model.as_str())
                || payload.get("harness").and_then(Value::as_str) != Some(binding.harness.as_str())
            {
                return Ok(None);
            }
        }
        "go_input" => {
            let state: Option<String> = sqlx::query_scalar(
                "select state from executions where id=$1 and conversation_id=$2",
            )
            .bind(execution_id)
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
            if state.as_deref() != Some("running") {
                return Ok(None);
            }
            if go_input_model_conflict(settings_model, pending_model, &conv_model, &binding.model) {
                return Ok(None);
            }
            let Some((input_id, input_state)): Option<(Uuid, String)> = sqlx::query_as(
                "select id, state from inputs where command_id=$1 and conversation_id=$2",
            )
            .bind(command_id)
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?
            else {
                return Ok(None);
            };
            if input_state != "dispatched" {
                return Ok(None);
            }
            let slot: Option<(String, Option<Uuid>, Option<i32>)> = sqlx::query_as(
                "select run_slot, run_slot_input_id, run_slot_attempt
                   from queue_state where conversation_id=$1",
            )
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((slot_name, slot_input, slot_attempt)) = slot else {
                return Ok(None);
            };
            if slot_name != "dispatching"
                || slot_input != Some(input_id)
                || slot_attempt != Some(command_attempt)
            {
                return Ok(None);
            }
            type TurnRowCheck = (Uuid, Uuid, String, String, String, String, String);
            let assignment: Option<TurnRowCheck> = sqlx::query_as(
                "select owner_id, conversation_id, harness, subscription, account, billing, state
                   from quota_turn_assignments where turn_id=$1 and transmission_started_at is null",
            )
            .bind(command_id)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((
                turn_owner,
                turn_conversation,
                turn_harness,
                turn_subscription,
                turn_account,
                turn_billing,
                turn_state,
            )) = assignment
            else {
                return Ok(None);
            };
            let expected_billing = match choice.pricing {
                GoPricing::Paid => "paid",
                GoPricing::Free => "free",
            };
            if turn_owner != choice.owner_id
                || turn_conversation != conversation_id
                || turn_harness != binding.harness
                || turn_subscription != GO_SUBSCRIPTION
                || turn_account != binding.account
                || turn_billing != expected_billing
                || turn_state != "assigned"
            {
                return Ok(None);
            }
        }
        "go_steer" => {
            let state: Option<String> = sqlx::query_scalar(
                "select state from executions where id=$1 and conversation_id=$2",
            )
            .bind(execution_id)
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
            if state.as_deref() != Some("running")
                || conv_model != binding.model
                || pending_model.is_some()
                || pending_effort.is_some()
                || settings_model.is_some()
                || settings_effort.is_some()
            {
                return Ok(None);
            }
            let Some((effective_model, effective_pricing)) =
                effective_named_binding_in_tx(&mut *conn, execution_id).await?
            else {
                return Ok(None);
            };
            if effective_model != binding.model || effective_pricing != binding.pricing {
                return Ok(None);
            }
            let Some(expected_running) = payload
                .get("expected_running_command_id")
                .and_then(Value::as_str)
                .and_then(|value| Uuid::parse_str(value).ok())
            else {
                return Ok(None);
            };
            let slot: Option<(String, Option<Uuid>)> = sqlx::query_as(
                "select run_slot, run_slot_input_id from queue_state where conversation_id=$1",
            )
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
            let Some((slot_name, Some(running_input_id))) = slot else {
                return Ok(None);
            };
            if slot_name != "running" {
                return Ok(None);
            }
            let running_command: Option<Uuid> = sqlx::query_scalar(
                "select command_id from inputs where id=$1 and conversation_id=$2",
            )
            .bind(running_input_id)
            .bind(conversation_id)
            .fetch_optional(&mut *conn)
            .await?;
            if running_command != Some(expected_running) {
                return Ok(None);
            }
            let Some(running_binding) = command_binding_in_tx(&mut *conn, expected_running).await?
            else {
                return Ok(None);
            };
            if running_binding.kind != "go_input"
                || running_binding.conversation_id != conversation_id
                || running_binding.execution_id != Some(execution_id)
                || running_binding.execution_generation != Some(generation)
                || running_binding.machine_id != binding.machine_id
                || running_binding.harness != binding.harness
                || running_binding.account != binding.account
                || running_binding.profile_id != binding.profile_id
                || running_binding.binding_revision != binding.binding_revision
                || running_binding.model != binding.model
                || running_binding.pricing != binding.pricing
            {
                return Ok(None);
            }
            let Some(target_command) = target_command else {
                return Ok(None);
            };
            let Some(target_binding) = command_binding_in_tx(&mut *conn, target_command).await?
            else {
                return Ok(None);
            };
            if target_binding.kind != "go_input"
                || target_binding.conversation_id != conversation_id
                || target_binding.machine_id != binding.machine_id
                || target_binding.harness != binding.harness
                || target_binding.account != binding.account
                || target_binding.profile_id != binding.profile_id
                || target_binding.binding_revision != binding.binding_revision
                || target_binding.model != binding.model
                || target_binding.pricing != binding.pricing
            {
                return Ok(None);
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(forecast))
}

/// Безопасно применить исход именованной команды, полученный от воркера.
/// Конфликт не доказывает отсутствие прежней передачи того же идентификатора,
/// поэтому неподтверждённый ввод переводится в явную восстановимую
/// неопределённость (пауза, свободный слот, неопределённый ход), старт — в
/// `owner_lost`, а вливание — в неопределённость без освобождения чужого слота.
/// Исходная квитанция, уже принятый ввод, журнал и квота не переписываются;
/// повтор, чужая/устаревшая попытка и смена соединения во время ожидания замка
/// игнорируются.
pub(crate) async fn apply_named_command_outcome<F>(
    pool: &PgPool,
    machine_id: Uuid,
    current_connection: Uuid,
    restore_generation: Uuid,
    outcome: &NamedGoCommandOutcome,
    still_current: F,
) -> Result<NamedOutcomeApply, sqlx::Error>
where
    F: FnOnce() -> bool,
{
    if !valid_named_go_command_outcome(outcome)
        || outcome.connection_id != current_connection.to_string()
        || outcome.restore_generation != restore_generation.to_string()
    {
        return Ok(NamedOutcomeApply::Ignored);
    }
    let kind = NamedGoCommandOutcomeKind::try_from(outcome.kind)
        .map_err(|_| sqlx::Error::Protocol("invalid named outcome kind".into()))?;
    if kind != NamedGoCommandOutcomeKind::Collision {
        return Ok(NamedOutcomeApply::Ignored);
    }
    let command_id = Uuid::parse_str(&outcome.command_id)
        .map_err(|_| sqlx::Error::Protocol("invalid named outcome command".into()))?;
    let attempt = i32::try_from(outcome.dispatch_attempt)
        .map_err(|_| sqlx::Error::Protocol("invalid named outcome attempt".into()))?;
    let mut tx = crate::db::begin(pool).await?;
    let applied = async {
        crate::go_named::prelock_named_input_pair_for_command_in_tx(&mut tx, command_id).await?;
        let conversation: Option<Uuid> = sqlx::query_scalar(
            "select q.conversation_id from queue_state q
               join commands c on c.conversation_id = q.conversation_id
              where c.id=$1 for update of q",
        )
        .bind(command_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(conversation_id) = conversation else {
            return Ok(false);
        };
        type CommandRow = (
            String,
            String,
            i32,
            Uuid,
            Uuid,
            Option<Uuid>,
            Option<String>,
            i32,
        );
        let row: Option<CommandRow> = sqlx::query_as(
            "select kind, delivery_state, dispatch_attempt, machine_id, conversation_id,
                    execution_id, last_status, last_status_rank
               from commands where id=$1 for update",
        )
        .bind(command_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((
            command_kind,
            delivery,
            row_attempt,
            row_machine,
            row_conversation,
            execution,
            last_status,
            last_rank,
        )) = row
        else {
            return Ok(false);
        };
        if row_machine != machine_id
            || row_conversation != conversation_id
            || row_attempt != attempt
            || delivery != "pending"
            || last_status.is_some()
            || last_rank != 0
            || !matches!(command_kind.as_str(), "go_start" | "go_input" | "go_steer")
        {
            return Ok(false);
        }
        if !still_current() {
            return Ok(false);
        }
        match command_kind.as_str() {
            "go_input" | "go_steer" => {
                let receipt = apply_input_receipt_in_tx(
                    &mut tx,
                    command_id,
                    attempt,
                    InputReceipt::AcceptanceUndetermined,
                    Uuid::now_v7(),
                )
                .await?;
                if !matches!(receipt, ApplyOutcome::Applied { .. }) {
                    return Ok(false);
                }
                let updated = sqlx::query(
                    "update commands
                        set last_status='collision', last_status_rank=3,
                            result=jsonb_build_object('status','collision')
                      where id=$1 and dispatch_attempt=$2
                        and delivery_state='completed'
                        and last_status='acceptance_undetermined'",
                )
                .bind(command_id)
                .bind(attempt)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                Ok(updated == 1)
            }
            "go_start" => {
                let Some(execution_id) = execution else {
                    return Ok(false);
                };
                let state: Option<String> = sqlx::query_scalar(
                    "select state from executions where id=$1 and conversation_id=$2",
                )
                .bind(execution_id)
                .bind(conversation_id)
                .fetch_optional(&mut *tx)
                .await?;
                if !matches!(state.as_deref(), Some("created" | "starting")) {
                    return Ok(false);
                }
                match crate::executions::set_state_in_tx(
                    &mut tx,
                    execution_id,
                    ExecutionState::OwnerLost,
                    None,
                    Uuid::now_v7(),
                )
                .await
                {
                    Ok(()) => {}
                    Err(ExecutionError::InvalidTransition { .. }) => return Ok(false),
                    Err(ExecutionError::Db(error)) => return Err(error),
                    Err(_) => {
                        return Err(sqlx::Error::Protocol(
                            "named start collision state failed".into(),
                        ));
                    }
                }
                let updated = sqlx::query(
                    "update commands
                        set delivery_state='completed',
                            completed_at=coalesce(completed_at,now()),
                            last_status='collision', last_status_rank=3,
                            result=jsonb_build_object('status','collision')
                      where id=$1 and dispatch_attempt=$2 and delivery_state='pending'
                        and last_status is null and last_status_rank=0",
                )
                .bind(command_id)
                .bind(attempt)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                Ok(updated == 1)
            }
            _ => Ok(false),
        }
    }
    .await;
    match applied {
        Ok(true) => {
            tx.commit().await?;
            Ok(NamedOutcomeApply::Conflict)
        }
        Ok(false) => {
            tx.rollback().await?;
            Ok(NamedOutcomeApply::Ignored)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NamedOutcomeApply {
    Conflict,
    Ignored,
}

pub(crate) fn proto_binding_from_value(value: &Value) -> Option<GoExecutionBinding> {
    let get = |key: &str| value.get(key).and_then(Value::as_str);
    let pricing = GoPricing::parse(get("pricing")?)?.to_wire();
    let binding = GoExecutionBinding {
        account: get("account")?.to_owned(),
        profile_id: get("profile_id")?.to_owned(),
        binding_revision: get("binding_revision")?.to_owned(),
        harness: get("harness")?.to_owned(),
        model: get("model")?.to_owned(),
        pricing,
    };
    valid_go_binding(&binding).then_some(binding)
}

#[cfg(test)]
mod tests;
