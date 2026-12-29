use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use canterlot_journal::{
    Journal, JournalError, JournalId, JournalOptions, PendingTruncation, TruncationDecision,
};
use canterlot_proto::limits::{self, LimitError, MAX_MESSAGE_BYTES};
use canterlot_proto::release::ReleaseGates;
use canterlot_proto::worker::ipc::OwnershipPhase;
use canterlot_proto::worker::v1::{
    Command, CommandRejected, CommandStored, GoExecutionBinding, GoNativeExecutionBinding,
    JournalCursor, JournalRecord, RecordBody, command, record_body,
};
use prost::Message;
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use uuid::Uuid;

use crate::ownership::OwnershipStore;

mod native;
#[cfg(feature = "test-seams")]
pub(crate) use native::InputReservation;
use native::{NATIVE_IDENTITY_VERSION, NativeAssignment, NativeCommandKind};
#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub use native::{NativeInputIssuance, NativeInputObservation};

#[derive(Debug, PartialEq, Eq)]
pub enum Accept {
    Stored {
        cj_seq: u64,
    },
    Redelivered {
        cj_seq: u64,
    },
    Duplicate,
    Stale,
    DroppedInvalidId,
    NativeRetryBlocked {
        reason: &'static str,
    },
    Rejected {
        cj_seq: u64,
        reason: &'static str,
    },
    /// Входящая именованная команда Go столкнулась с уже известным ID:
    /// отказ без квитанции и без изменения прежней записи.
    Collision,
}

pub(crate) enum NativeHandoffReservation {
    New,
    Existing,
    FirstStart(UnwrittenNativeStart),
    PendingInputControls(Vec<Command>),
}

pub(crate) struct NativeInputReceipt<'a> {
    pub execution_id: &'a str,
    pub generation: u64,
    pub attempt: u32,
    pub handoff: bool,
    outcome: NativeInputControlOutcome,
}

impl NativeInputReceipt<'_> {
    pub(crate) fn control_outcome(&self, cancel: bool) -> Option<bool> {
        if self.outcome.prevented {
            return Some(true);
        }
        let refused = if cancel {
            self.outcome.cancel_lost
        } else {
            self.outcome.withdraw_refused
        };
        (refused || self.outcome.input_rejected).then_some(false)
    }
}

/// Значение выдаётся только при первом разрешении записи Start и живёт до её первого опроса.
pub(crate) struct UnwrittenNativeStart {
    command: Box<Command>,
    authorization: NativeGoAdmissionAuthorized,
}

/// Явное разрешение на приватный путь именованных команд. Вне тестов
/// создаётся только локальным включением именованного Go после подтверждённого
/// третьего барьера.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct NamedGoAdmissionAuthorized {
    _private: (),
}

impl NamedGoAdmissionAuthorized {
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self { _private: () }
    }

    fn consume(self) {}
}

/// Явное разрешение локального первого перехода на барьер чтения третьей
/// версии. Создаётся только открытым выпускным рубильником исполнения Go или
/// тестовым швом.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct NamedGoLocalOptInAuthorized {
    _private: (),
}

impl NamedGoLocalOptInAuthorized {
    #[cfg(any(test, feature = "test-seams"))]
    pub fn for_test() -> Self {
        Self { _private: () }
    }

    /// Выдаётся только включённым выпускным рубильником; булево значение
    /// нельзя прийти из конфига или среды.
    pub(crate) fn from_release_gate(gates: ReleaseGates) -> Option<Self> {
        gates.go_execution().then_some(Self { _private: () })
    }

    fn consume(self) {}
}

/// Итог локального первого включения именованного Go. `Deferred` не меняет
/// ни метаданных, ни журналов: обычная работа продолжается на прежнем пути.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedGoLocalOptInOutcome {
    Activated,
    Deferred(NamedGoLocalOptInDeferral),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedGoLocalOptInDeferral {
    RollbackIntent,
    ActiveOwnership,
    AmbiguousOwnership,
    UnfinishedJournal,
    LocalProfileRequired,
    LocalProfileUnavailable,
}

/// Результат попытки вместе с допуском к именованным командам. Допуск есть
/// только при подтверждённом третьем барьере под закрытым выпуском.
#[doc(hidden)]
pub struct NamedGoLocalOptIn {
    pub outcome: NamedGoLocalOptInOutcome,
    admission: Option<NamedGoAdmissionAuthorized>,
}

impl NamedGoLocalOptIn {
    pub fn admission(&self) -> Option<NamedGoAdmissionAuthorized> {
        self.admission
    }

    pub(crate) fn deferred(deferral: NamedGoLocalOptInDeferral) -> Self {
        Self {
            outcome: NamedGoLocalOptInOutcome::Deferred(deferral),
            admission: None,
        }
    }
}

/// Исключительная аренда выдачи должна оставаться закрытой до записи обоих
/// свидетельств.
#[doc(hidden)]
pub struct NativeGoLocalOptInAuthorized {
    _issuance: tokio::sync::OwnedRwLockWriteGuard<()>,
}

impl NativeGoLocalOptInAuthorized {
    pub(crate) fn new(issuance: tokio::sync::OwnedRwLockWriteGuard<()>) -> Self {
        Self {
            _issuance: issuance,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            _issuance: std::sync::Arc::new(tokio::sync::RwLock::new(()))
                .try_write_owned()
                .unwrap(),
        }
    }
}

/// Допуск относится к одному журналу и поколению восстановления.
#[doc(hidden)]
#[derive(Clone, Copy)]
pub struct NativeGoAdmissionAuthorized {
    #[cfg(feature = "test-seams")]
    opening: Uuid,
    journal: JournalId,
    restore_generation: Uuid,
}

#[doc(hidden)]
pub struct NativeGoLocalOptIn {
    pub outcome: NamedGoLocalOptInOutcome,
    admission: Option<NativeGoAdmissionAuthorized>,
}

impl NativeGoLocalOptIn {
    pub fn admission(&self) -> Option<NativeGoAdmissionAuthorized> {
        self.admission
    }
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("insecure_data_dir")]
    InsecureDataDir,
    #[error("store needs to be reopened after a write failure")]
    NeedsReopen,
    #[error("store I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("journal error: {0}")]
    Journal(#[from] JournalError),
    #[error("CJ acknowledgement is beyond the journal end")]
    CjAckBeyondEnd,
    #[error("CJ is sealed; local recovery is required before connecting")]
    CjSealed,
    #[error("local journal {0} is sealed; local recovery is required")]
    LocalSealed(&'static str),
    #[error("invalid command ID: {0}")]
    InvalidCommandId(#[from] uuid::Error),
    #[error("command exceeds protocol limits: {0:?}")]
    Limits(LimitError),
    #[error("invalid CJ record: {0}")]
    Decode(#[from] prost::DecodeError),
    #[error("invalid local metadata: {0}")]
    Metadata(#[from] toml::de::Error),
    #[error("cannot encode local metadata: {0}")]
    EncodeMetadata(#[from] toml::ser::Error),
    #[error("local metadata is not UTF-8: {0}")]
    MetadataUtf8(#[from] std::str::Utf8Error),
    #[error("reader floor state is unsafe: {0}")]
    ReaderFloor(&'static str),
    #[error("reader floor transition is blocked by a rollback in progress")]
    ReaderFloorBlocked,
    #[error("native evidence does not match the store restore generation")]
    NativeRestoreGenerationMismatch,
}

pub(crate) fn check_native_restore_generation(
    binding: &GoNativeExecutionBinding,
    generation: Option<Uuid>,
) -> Result<(), StoreError> {
    if Uuid::parse_str(&binding.restore_generation)
        .ok()
        .is_some_and(|pinned| Some(pinned) == generation)
    {
        Ok(())
    } else {
        Err(StoreError::NativeRestoreGenerationMismatch)
    }
}

impl StoreError {
    /// Слово для `<data_dir>/fatal`: запечатанный журнал перезапуск не вылечит.
    pub fn fatal_reason(&self) -> Option<&'static str> {
        matches!(self, Self::CjSealed | Self::LocalSealed(_))
            .then_some(crate::fatal::JOURNAL_SEALED)
    }
}

const RECEIPT_IDENTITY_VERSION: u32 = 1;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NamedCommandKindV1 {
    Start,
    Input,
    Steer,
}

impl NamedCommandKindV1 {
    fn name(self) -> &'static str {
        match self {
            Self::Start => "go_start",
            Self::Input => "go_input",
            Self::Steer => "go_steer",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "go_start" => Some(Self::Start),
            "go_input" => Some(Self::Input),
            "go_steer" => Some(Self::Steer),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NamedBindingV1 {
    account: String,
    profile_id: String,
    binding_revision: String,
    harness: String,
    model: String,
    pricing: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NamedAssignmentV1 {
    kind: NamedCommandKindV1,
    execution_id: String,
    execution_generation: u64,
    input_id: Option<String>,
    conversation_id: String,
    expected_running_command_id: Option<String>,
    binding: NamedBindingV1,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ReceiptIdentity {
    Named(Box<NamedAssignmentV1>),
    Rejected(NamedCommandKindV1),
    Native(Box<NativeAssignment>),
    NativeRejected(NativeCommandKind),
    Blocked,
}

impl ReceiptIdentity {
    fn from_assignment(assignment: &NamedAssignmentV1) -> Self {
        Self::Named(Box::new(assignment.clone()))
    }

    fn rejected(kind: NamedCommandKindV1) -> Self {
        Self::Rejected(kind)
    }

    fn from_blocked() -> Self {
        Self::Blocked
    }

    fn matches_assignment(&self, incoming: &NamedAssignmentV1) -> bool {
        matches!(self, Self::Named(existing) if existing.as_ref() == incoming)
    }

    fn validate(&self) -> Result<(), StoreError> {
        match self {
            Self::Named(assignment) if valid_named_assignment(assignment.as_ref()) => Ok(()),
            Self::Rejected(_) | Self::NativeRejected(_) | Self::Blocked => Ok(()),
            Self::Native(assignment) if assignment.valid() => Ok(()),
            Self::Native(_) => Err(StoreError::ReaderFloor("invalid native receipt identity")),
            Self::Named(_) => Err(StoreError::ReaderFloor("invalid named receipt identity")),
        }
    }

    fn is_native(&self) -> bool {
        matches!(self, Self::Native(_) | Self::NativeRejected(_))
    }

    fn is_assignment(&self) -> bool {
        matches!(self, Self::Named(_) | Self::Native(_))
    }

    fn valid_rejection_reason(&self, reason: &str) -> bool {
        if self.is_native() {
            canterlot_proto::go_native_execution::valid_native_rejection_reason(reason)
        } else {
            valid_named_rejection_reason(reason)
        }
    }

    fn is_blocked(&self) -> bool {
        matches!(self, Self::Blocked)
    }
}

impl Serialize for ReceiptIdentity {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(None)?;
        let version = if self.is_native() {
            NATIVE_IDENTITY_VERSION
        } else {
            i64::from(RECEIPT_IDENTITY_VERSION)
        };
        map.serialize_entry("version", &version)?;
        match self {
            Self::Native(assignment) => {
                map.serialize_entry("type", "native")?;
                let fields = toml::Table::try_from(assignment.as_ref())
                    .map_err(serde::ser::Error::custom)?;
                for (key, value) in fields {
                    map.serialize_entry(&key, &value)?;
                }
            }
            Self::NativeRejected(kind) => {
                map.serialize_entry("type", "native_rejected")?;
                map.serialize_entry("kind", kind)?;
            }
            Self::Named(assignment) => {
                map.serialize_entry("type", "named")?;
                map.serialize_entry("kind", assignment.kind.name())?;
                map.serialize_entry("execution_id", &assignment.execution_id)?;
                map.serialize_entry("execution_generation", &assignment.execution_generation)?;
                map.serialize_entry("conversation_id", &assignment.conversation_id)?;
                if let Some(input_id) = &assignment.input_id {
                    map.serialize_entry("input_id", input_id)?;
                }
                if let Some(target) = &assignment.expected_running_command_id {
                    map.serialize_entry("expected_running_command_id", target)?;
                }
                map.serialize_entry("account", &assignment.binding.account)?;
                map.serialize_entry("profile_id", &assignment.binding.profile_id)?;
                map.serialize_entry("binding_revision", &assignment.binding.binding_revision)?;
                map.serialize_entry("harness", &assignment.binding.harness)?;
                map.serialize_entry("model", &assignment.binding.model)?;
                map.serialize_entry("pricing", &assignment.binding.pricing)?;
            }
            Self::Rejected(kind) => {
                map.serialize_entry("type", "rejected")?;
                map.serialize_entry("kind", kind.name())?;
            }
            Self::Blocked => {
                map.serialize_entry("type", "blocked")?;
            }
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for ReceiptIdentity {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct IdentityVisitor;
        impl<'de> Visitor<'de> for IdentityVisitor {
            type Value = ReceiptIdentity;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a versioned named receipt identity")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut fields = BTreeMap::<String, toml::Value>::new();
                while let Some(key) = map.next_key::<String>()? {
                    if fields.contains_key(&key) {
                        return Err(serde::de::Error::custom("duplicate receipt identity field"));
                    }
                    let value = map.next_value::<toml::Value>()?;
                    fields.insert(key, value);
                }
                parse_receipt_identity_fields(fields).map_err(serde::de::Error::custom)
            }
        }
        deserializer.deserialize_map(IdentityVisitor)
    }
}

fn take_identity_string(
    fields: &mut BTreeMap<String, toml::Value>,
    key: &str,
) -> Result<String, String> {
    match fields.remove(key) {
        Some(toml::Value::String(value)) => Ok(value),
        Some(_) => Err("invalid named receipt identity field".into()),
        None => Err("missing named receipt identity field".into()),
    }
}

fn take_identity_optional_string(
    fields: &mut BTreeMap<String, toml::Value>,
    key: &str,
) -> Result<Option<String>, String> {
    match fields.remove(key) {
        Some(toml::Value::String(value)) => Ok(Some(value)),
        Some(_) => Err("invalid named receipt identity field".into()),
        None => Ok(None),
    }
}

fn take_identity_integer(
    fields: &mut BTreeMap<String, toml::Value>,
    key: &str,
) -> Result<i64, String> {
    match fields.remove(key) {
        Some(toml::Value::Integer(value)) => Ok(value),
        Some(_) => Err("invalid named receipt identity field".into()),
        None => Err("missing named receipt identity field".into()),
    }
}

fn parse_receipt_identity_fields(
    mut fields: BTreeMap<String, toml::Value>,
) -> Result<ReceiptIdentity, String> {
    let version = take_identity_integer(&mut fields, "version")?;
    if version == NATIVE_IDENTITY_VERSION {
        return native::parse_identity(fields);
    }
    if version != i64::from(RECEIPT_IDENTITY_VERSION) {
        return Err("unsupported named receipt identity version".into());
    }
    let form = take_identity_string(&mut fields, "type")?;
    let identity = match form.as_str() {
        "named" => {
            let kind = NamedCommandKindV1::parse(&take_identity_string(&mut fields, "kind")?)
                .ok_or_else(|| "invalid named receipt kind".to_owned())?;
            let execution_id = take_identity_string(&mut fields, "execution_id")?;
            let execution_generation =
                u64::try_from(take_identity_integer(&mut fields, "execution_generation")?)
                    .map_err(|_| "invalid named execution generation".to_owned())?;
            let conversation_id = take_identity_string(&mut fields, "conversation_id")?;
            let input_id = take_identity_optional_string(&mut fields, "input_id")?;
            let expected_running_command_id =
                take_identity_optional_string(&mut fields, "expected_running_command_id")?;
            let pricing = i32::try_from(take_identity_integer(&mut fields, "pricing")?)
                .map_err(|_| "invalid named pricing".to_owned())?;
            let binding = NamedBindingV1 {
                account: take_identity_string(&mut fields, "account")?,
                profile_id: take_identity_string(&mut fields, "profile_id")?,
                binding_revision: take_identity_string(&mut fields, "binding_revision")?,
                harness: take_identity_string(&mut fields, "harness")?,
                model: take_identity_string(&mut fields, "model")?,
                pricing,
            };
            ReceiptIdentity::Named(Box::new(NamedAssignmentV1 {
                kind,
                execution_id,
                execution_generation,
                input_id,
                conversation_id,
                expected_running_command_id,
                binding,
            }))
        }
        "rejected" => {
            let kind = NamedCommandKindV1::parse(&take_identity_string(&mut fields, "kind")?)
                .ok_or_else(|| "invalid named receipt kind".to_owned())?;
            ReceiptIdentity::Rejected(kind)
        }
        "blocked" => ReceiptIdentity::Blocked,
        _ => return Err("unknown named receipt identity type".into()),
    };
    if !fields.is_empty() {
        return Err("unexpected named receipt identity field".into());
    }
    Ok(identity)
}

fn canonical_non_nil_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|id| !id.is_nil() && id.to_string() == value)
}

fn valid_steer_target(value: &str) -> bool {
    value.is_empty() || canonical_non_nil_uuid(value)
}

fn valid_go_model_name(model: &str) -> bool {
    let Some(id) = model.strip_prefix("opencode-go/") else {
        return false;
    };
    !id.is_empty()
        && !id.contains('/')
        && !id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '*')
}

fn valid_named_rejection_reason(reason: &str) -> bool {
    limits::valid_named_go_rejection_reason(reason)
}

/// Стабильный код причины отказа именованной команде; неизвестная причина
/// сворачивается к общему отказу, чтобы журнал не получил недоверенную строку.
pub(crate) fn normalize_named_rejection_reason(reason: &str) -> &'static str {
    limits::normalize_named_go_rejection_reason(reason)
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct NativeInputControlOutcome {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    prevented: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    cancel_lost: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    withdraw_refused: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    input_rejected: bool,
}

impl NativeInputControlOutcome {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn includes(&self, previous: Self) -> bool {
        (!previous.prevented || self.prevented)
            && (!previous.cancel_lost || self.cancel_lost)
            && (!previous.withdraw_refused || self.withdraw_refused)
            && (!previous.input_rejected || self.input_rejected)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct ReceiptEntry {
    command_id: String,
    attempt: u32,
    class: ReceiptClass,
    #[serde(default)]
    inbox_seq: Option<u64>,
    #[serde(default)]
    terminal: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    transmitted: bool,
    /// До попытки записи IPC фиксирует номер попытки. Сам факт передачи
    /// следует только из SJ, поэтому закреплённый кадр можно доиграть.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    native_handoff: bool,
    /// Итоги сопровождения на текущей попытке остаются после подтверждения SJ.
    #[serde(default, skip_serializing_if = "NativeInputControlOutcome::is_empty")]
    native_input_control: NativeInputControlOutcome,
    /// Доказательство, что сопровождению ещё не разрешали запись Start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    native_start_unissued: bool,
    #[serde(default)]
    pilot_v1: bool,
    /// Исполнение, которому принадлежала команда: по нему `ForgetConversation` находит
    /// квитанции удалённого разговора. У старых записей поля нет; тогда исполнение
    /// восстанавливается из записи inbox, пока она жива.
    #[serde(default)]
    execution_id: Option<String>,
    /// Надгробие: квитанция удалена вместе с разговором. Пока в `CJ` или inbox есть запись
    /// этой команды, надгробие не даёт сверке создать квитанцию заново; сама команда
    /// дубликатом не считается.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    forgotten: bool,
    /// Версионированная неизменяемая привязка именованной операции. У прежних
    /// квитанций поля нет; отсутствие само по себе не делает запись именованной.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<ReceiptIdentity>,
    /// Именованный отказ записан в журнал квитанций до CJ; при сверке
    /// недостающий факт CJ дописывается один раз, а затем флаг снимается.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pending_rejection: bool,
    /// Короткая причина незавершённого именованного отказа для восстановления CJ.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rejection_reason: Option<String>,
    /// Законный отказ уже принятой именованной команды до передачи: в CJ
    /// остаётся и `CommandStored`, и `CommandRejected`, поэтому квитанция
    /// хранит ту же неизменяемую личность и явную причину отказа.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    post_store_rejection: Option<String>,
    /// Причина отказа уже записана, но факт CJ или снятие флага ещё не
    /// подтверждены; сверка дописывает недостающее без дубля.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pending_post_store_rejection: bool,
}

fn named_command_kind(kind: &Option<command::Kind>) -> Option<NamedCommandKindV1> {
    match kind {
        Some(command::Kind::GoStart(_)) => Some(NamedCommandKindV1::Start),
        Some(command::Kind::GoInput(_)) => Some(NamedCommandKindV1::Input),
        Some(command::Kind::GoSteer(_)) => Some(NamedCommandKindV1::Steer),
        _ => None,
    }
}

fn named_assignment_from_command(cmd: &Command) -> Option<NamedAssignmentV1> {
    if !canonical_non_nil_uuid(&cmd.command_id) || cmd.dispatch_attempt == 0 {
        return None;
    }
    let (kind, binding, input_id, conversation_id, expected_running_command_id) = match &cmd.kind {
        Some(command::Kind::GoStart(go)) => {
            if !limits::valid_go_start(go) {
                return None;
            }
            let start = go.start.as_ref()?;
            let binding = go.binding.as_ref()?;
            (
                NamedCommandKindV1::Start,
                binding,
                None,
                start.conversation_id.clone(),
                None,
            )
        }
        Some(command::Kind::GoInput(go)) => {
            if !limits::valid_go_input(go) {
                return None;
            }
            let input = go.input.as_ref()?;
            let binding = go.binding.as_ref()?;
            (
                NamedCommandKindV1::Input,
                binding,
                Some(input.input_id.clone()),
                input.conversation_id.clone(),
                None,
            )
        }
        Some(command::Kind::GoSteer(go)) => {
            if !limits::valid_go_steer(go) {
                return None;
            }
            let steer = go.steer.as_ref()?;
            let binding = go.binding.as_ref()?;
            (
                NamedCommandKindV1::Steer,
                binding,
                Some(steer.input_id.clone()),
                steer.conversation_id.clone(),
                Some(steer.expected_running_command_id.clone()),
            )
        }
        _ => return None,
    };
    let assignment = NamedAssignmentV1 {
        kind,
        execution_id: cmd.execution_id.clone(),
        execution_generation: cmd.execution_generation,
        input_id,
        conversation_id,
        expected_running_command_id,
        binding: NamedBindingV1 {
            account: binding.account.clone(),
            profile_id: binding.profile_id.clone(),
            binding_revision: binding.binding_revision.clone(),
            harness: binding.harness.clone(),
            model: binding.model.clone(),
            pricing: binding.pricing,
        },
    };
    valid_named_assignment(&assignment).then_some(assignment)
}

fn valid_named_assignment(assignment: &NamedAssignmentV1) -> bool {
    if !canonical_non_nil_uuid(&assignment.execution_id)
        || !canonical_non_nil_uuid(&assignment.conversation_id)
        || assignment.execution_generation == 0
        || assignment.execution_generation > i64::MAX as u64
    {
        return false;
    }
    let binding = GoExecutionBinding {
        account: assignment.binding.account.clone(),
        profile_id: assignment.binding.profile_id.clone(),
        binding_revision: assignment.binding.binding_revision.clone(),
        harness: assignment.binding.harness.clone(),
        model: assignment.binding.model.clone(),
        pricing: assignment.binding.pricing,
    };
    if !limits::valid_go_binding(&binding)
        || !canonical_non_nil_uuid(&assignment.binding.profile_id)
        || !canonical_non_nil_uuid(&assignment.binding.binding_revision)
        || !valid_go_model_name(&assignment.binding.model)
    {
        return false;
    }
    match assignment.kind {
        NamedCommandKindV1::Start => {
            assignment.input_id.is_none() && assignment.expected_running_command_id.is_none()
        }
        NamedCommandKindV1::Input => {
            assignment
                .input_id
                .as_deref()
                .is_some_and(canonical_non_nil_uuid)
                && assignment.expected_running_command_id.is_none()
        }
        NamedCommandKindV1::Steer => {
            assignment
                .input_id
                .as_deref()
                .is_some_and(canonical_non_nil_uuid)
                && assignment
                    .expected_running_command_id
                    .as_deref()
                    .is_some_and(valid_steer_target)
        }
    }
}

fn validate_receipt_entry(entry: &ReceiptEntry) -> Result<(), StoreError> {
    let valid_reason = |reason: &str| {
        entry
            .identity
            .as_ref()
            .is_some_and(|identity| identity.valid_rejection_reason(reason))
    };
    let native_rejected = matches!(entry.identity, Some(ReceiptIdentity::NativeRejected(_)));
    if entry.native_handoff
        && (!matches!(entry.identity, Some(ReceiptIdentity::Native(_)))
            || !matches!(entry.class, ReceiptClass::Stored)
            || entry.forgotten)
    {
        return Err(StoreError::ReaderFloor(
            "native handoff requires a stored assignment",
        ));
    }
    if !entry.native_input_control.is_empty()
        && (!entry.native_handoff
            || !matches!(&entry.identity, Some(ReceiptIdentity::Native(assignment))
                if assignment.kind == NativeCommandKind::Input))
    {
        return Err(StoreError::ReaderFloor(
            "native control outcome requires an Input handoff",
        ));
    }
    if entry.native_start_unissued
        && (!entry.native_handoff
            || entry.transmitted
            || !matches!(&entry.identity, Some(ReceiptIdentity::Native(assignment))
            if assignment.kind == NativeCommandKind::Start))
    {
        return Err(StoreError::ReaderFloor(
            "unissued native start lacks its reservation",
        ));
    }
    if entry.pending_rejection || native_rejected {
        if !matches!(entry.class, ReceiptClass::Rejected) || entry.forgotten || !entry.terminal {
            return Err(StoreError::ReaderFloor("invalid pending named rejection"));
        }
        if !entry.rejection_reason.as_deref().is_some_and(valid_reason) {
            return Err(StoreError::ReaderFloor("invalid named rejection reason"));
        }
    } else if entry.rejection_reason.is_some() {
        return Err(StoreError::ReaderFloor("unexpected named rejection reason"));
    }
    if entry.pending_post_store_rejection && entry.post_store_rejection.is_none() {
        return Err(StoreError::ReaderFloor(
            "invalid pending named post-store rejection",
        ));
    }
    if let Some(reason) = &entry.post_store_rejection
        && (!valid_reason(reason)
            || !entry.terminal
            || !matches!(entry.class, ReceiptClass::Stored)
            || !entry
                .identity
                .as_ref()
                .is_some_and(ReceiptIdentity::is_assignment)
            || entry.forgotten
            || entry.transmitted)
    {
        return Err(StoreError::ReaderFloor(
            "invalid named post-store rejection proof",
        ));
    }
    if let Some(identity) = &entry.identity {
        identity.validate()?;
        if !canonical_non_nil_uuid(&entry.command_id) {
            return Err(StoreError::ReaderFloor("invalid named receipt command id"));
        }
        match identity {
            ReceiptIdentity::Named(assignment) => {
                if entry.forgotten
                    || entry.execution_id.as_deref() != Some(assignment.execution_id.as_str())
                    || entry.attempt == 0
                    || entry.pilot_v1
                {
                    return Err(StoreError::ReaderFloor("invalid named receipt entry"));
                }
                if matches!(entry.class, ReceiptClass::Rejected) && !entry.terminal {
                    return Err(StoreError::ReaderFloor("named rejection is not terminal"));
                }
            }
            ReceiptIdentity::Native(assignment) => {
                if entry.forgotten
                    || entry.class != ReceiptClass::Stored
                    || entry.execution_id.as_deref() != Some(assignment.execution_id.as_str())
                    || entry.attempt == 0
                    || i32::try_from(entry.attempt).is_err()
                    || entry.inbox_seq.is_none()
                {
                    return Err(StoreError::ReaderFloor("invalid native receipt entry"));
                }
            }
            ReceiptIdentity::Rejected(_) | ReceiptIdentity::NativeRejected(_) => {
                if entry.forgotten
                    || !matches!(entry.class, ReceiptClass::Rejected)
                    || !entry.terminal
                    || entry.execution_id.is_some()
                    || entry.inbox_seq.is_some()
                    || entry.transmitted
                    || entry.pilot_v1
                {
                    return Err(StoreError::ReaderFloor("invalid named rejection receipt"));
                }
            }
            ReceiptIdentity::Blocked => {
                if !entry.forgotten
                    || !matches!(entry.class, ReceiptClass::Stored)
                    || !entry.terminal
                    || entry.execution_id.is_some()
                    || entry.inbox_seq.is_some()
                    || entry.transmitted
                    || entry.pilot_v1
                {
                    return Err(StoreError::ReaderFloor("invalid named blocked tombstone"));
                }
            }
        }
    } else if entry.pending_rejection
        || entry.rejection_reason.is_some()
        || entry.post_store_rejection.is_some()
        || entry.pending_post_store_rejection
    {
        return Err(StoreError::ReaderFloor("named rejection proof is missing"));
    }
    if entry.forgotten {
        if let Some(identity) = &entry.identity
            && !identity.is_blocked()
        {
            return Err(StoreError::ReaderFloor("named tombstone retained identity"));
        }
    } else if entry
        .identity
        .as_ref()
        .is_some_and(ReceiptIdentity::is_blocked)
    {
        return Err(StoreError::ReaderFloor(
            "blocked tombstone is not forgotten",
        ));
    }
    Ok(())
}

fn validate_receipt_transition(
    previous: &ReceiptEntry,
    next: &ReceiptEntry,
) -> Result<(), StoreError> {
    if previous.identity.is_none() && next.identity.is_none() {
        return Ok(());
    }
    let (Some(previous_identity), Some(next_identity)) = (&previous.identity, &next.identity)
    else {
        return Err(StoreError::ReaderFloor(
            "named and legacy receipt history mixed",
        ));
    };
    if previous_identity != next_identity {
        return Err(StoreError::ReaderFloor("named receipt identity changed"));
    }
    if next.attempt < previous.attempt {
        return Err(StoreError::ReaderFloor("named receipt attempt regressed"));
    }
    if previous_identity.is_native()
        && next.attempt > previous.attempt
        && (previous.terminal || previous.transmitted)
    {
        return Err(StoreError::ReaderFloor(
            "closed native receipt attempt advanced",
        ));
    }
    if previous_identity.is_native() && previous.rejection_reason != next.rejection_reason {
        return Err(StoreError::ReaderFloor("native rejection proof changed"));
    }
    if matches!(
        previous_identity,
        ReceiptIdentity::Rejected(_) | ReceiptIdentity::Blocked
    ) && next.attempt != previous.attempt
    {
        return Err(StoreError::ReaderFloor(
            "rejected named receipt attempt advanced",
        ));
    }
    if next.attempt == previous.attempt {
        if previous.class != next.class {
            return Err(StoreError::ReaderFloor("named receipt class changed"));
        }
        if previous.forgotten != next.forgotten {
            return Err(StoreError::ReaderFloor("named receipt forgotten changed"));
        }
        if previous.inbox_seq.is_some() && previous.inbox_seq != next.inbox_seq {
            return Err(StoreError::ReaderFloor("named receipt inbox changed"));
        }
        if next.native_start_unissued
            && !previous.native_start_unissued
            && (previous.terminal || previous.transmitted)
        {
            return Err(StoreError::ReaderFloor(
                "unissued native start proof appeared on closed receipt",
            ));
        }
        if previous.native_handoff && !next.native_handoff {
            return Err(StoreError::ReaderFloor("native handoff evidence regressed"));
        }
        if !next
            .native_input_control
            .includes(previous.native_input_control)
        {
            return Err(StoreError::ReaderFloor("native control outcome regressed"));
        }
        if previous.transmitted && !next.transmitted {
            return Err(StoreError::ReaderFloor(
                "named transmission evidence regressed",
            ));
        }
        if previous.terminal && !next.terminal {
            return Err(StoreError::ReaderFloor("named terminal evidence regressed"));
        }
        if next.pending_rejection && !previous.pending_rejection {
            return Err(StoreError::ReaderFloor("named rejection proof reappeared"));
        }
        if previous.pending_rejection
            && next.pending_rejection
            && previous.rejection_reason != next.rejection_reason
        {
            return Err(StoreError::ReaderFloor("named rejection proof changed"));
        }
        match (&previous.post_store_rejection, &next.post_store_rejection) {
            (None, Some(_)) => {
                if previous.terminal || !next.terminal || previous.transmitted {
                    return Err(StoreError::ReaderFloor(
                        "named post-store rejection appeared on closed receipt",
                    ));
                }
            }
            (Some(old), Some(new)) if old != new => {
                return Err(StoreError::ReaderFloor(
                    "named post-store rejection reason changed",
                ));
            }
            (Some(_), None) => {
                return Err(StoreError::ReaderFloor(
                    "named post-store rejection proof disappeared",
                ));
            }
            _ => {}
        }
        if next.pending_post_store_rejection
            && !previous.pending_post_store_rejection
            && previous.post_store_rejection.is_some()
        {
            return Err(StoreError::ReaderFloor(
                "named post-store rejection proof reappeared",
            ));
        }
    } else {
        if previous.native_handoff || next.native_handoff {
            return Err(StoreError::ReaderFloor("native handoff attempt changed"));
        }
        if next.post_store_rejection.is_some() || next.pending_post_store_rejection {
            return Err(StoreError::ReaderFloor(
                "named post-store rejection changed attempt",
            ));
        }
        if previous.forgotten || next.forgotten {
            return Err(StoreError::ReaderFloor(
                "forgotten named receipt attempt advanced",
            ));
        }
        if previous.transmitted && !next.transmitted {
            return Err(StoreError::ReaderFloor(
                "named transmission evidence regressed",
            ));
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandState {
    pub attempt: u32,
    pub class: ReceiptClass,
    pub inbox_seq: Option<u64>,
    pub terminal: bool,
    pub transmitted: bool,
    pub pilot_v1: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptClass {
    Stored,
    Rejected,
}

/// Версия прежнего барьера чтения в локальном `hub.toml` и втором свидетельстве.
const READER_FLOOR_VERSION: u32 = 2;
/// Версия барьера чтения для именованных данных Go.
const READER_FLOOR_THREE_VERSION: u32 = 3;
/// Версия барьера для нативных квитанций и владений Go.
const READER_FLOOR_FOUR_VERSION: u32 = 4;
/// Основной барьер от старого читателя; второе свидетельство только доказывает,
/// что при пропавшем или повреждённом `hub.toml` это не чистый первый запуск.
const READER_FLOOR_WITNESS: &str = ".bound-reader-floor.toml";
/// Намерение установщика вернуть совместимый релиз; переход обязан его переждать.
const READER_ROLLBACK_INTENT: &str = ".bound-reader-rollback.toml";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum ReaderFloorLevel {
    #[default]
    Legacy,
    V2,
    V3,
    V4,
}

impl ReaderFloorLevel {
    fn from_version(version: u32) -> Option<Self> {
        match version {
            READER_FLOOR_VERSION => Some(Self::V2),
            READER_FLOOR_THREE_VERSION => Some(Self::V3),
            READER_FLOOR_FOUR_VERSION => Some(Self::V4),
            _ => None,
        }
    }

    fn version(self) -> Option<u32> {
        match self {
            Self::Legacy => None,
            Self::V2 => Some(READER_FLOOR_VERSION),
            Self::V3 => Some(READER_FLOOR_THREE_VERSION),
            Self::V4 => Some(READER_FLOOR_FOUR_VERSION),
        }
    }
}

#[derive(Default)]
struct HubState {
    restore_generation: Option<Uuid>,
    floor: ReaderFloorLevel,
    floor_witness_synced: Option<ReaderFloorLevel>,
}

struct LoadedHubState {
    hub: HubState,
    witness: Option<ReaderFloorLevel>,
}

#[derive(Serialize)]
struct PlainHubState {
    restore_generation: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReaderFloorWitness {
    version: u32,
}

#[cfg(any(test, feature = "test-seams"))]
thread_local! {
    static BEFORE_READER_FLOOR_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Тестовый шов: сигнал непосредственно перед фактическим захватом замка каталога.
#[cfg(any(test, feature = "test-seams"))]
#[doc(hidden)]
pub fn set_before_reader_floor_lock_hook(hook: impl FnOnce() + 'static) {
    BEFORE_READER_FLOOR_LOCK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(any(test, feature = "test-seams"))]
fn run_before_reader_floor_lock_hook() {
    BEFORE_READER_FLOOR_LOCK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

#[cfg(not(any(test, feature = "test-seams")))]
fn run_before_reader_floor_lock_hook() {}

pub struct WorkerStore {
    // Квитанция не хранит предложение. Повторное открытие, даже с тем же
    // UUID журнала, не может подтвердить непрерывность старого допуска.
    #[cfg(feature = "test-seams")]
    opening: Uuid,
    #[cfg(feature = "test-seams")]
    input_lineage: Option<native::InputLineage>,
    #[cfg(feature = "fault-injection")]
    probe: Option<crate::fault_injection::StoreProbe>,
    poisoned: bool,
    #[cfg(test)]
    fail_after: Option<tests::AppendPoint>,
    #[cfg(test)]
    fail_disk_full: bool,
    #[cfg(test)]
    fail_floor_witness: bool,
    #[cfg(test)]
    fail_floor_witness_after_rename: bool,
    #[cfg(test)]
    fail_floor_confirm_sync: bool,
    data_dir: PathBuf,
    pub(crate) data_identity: (u64, u64),
    cj: Journal,
    /// Конец `CJ` при открытии, до восстановления: по нему первый рукопожатие ловит
    /// потерю целого хвоста, которую чистый файл больше не показывает.
    cj_open_last_seq: u64,
    inbox: Journal,
    receipts: Journal,
    ownership: OwnershipStore,
    index: HashMap<String, ReceiptEntry>,
    /// Надгробия удалённых квитанций; живут, пока `CJ` или inbox ещё помнят команду.
    forgotten: HashMap<String, ReceiptEntry>,
    // Пока CJ не сверен, запись inbox без квитанции уже занимает ID команды.
    deferred_native: HashSet<String>,
    hub: HubState,
    cancelled_starts: CancelledStarts,
    #[cfg(test)]
    crash_after: Option<tests::AppendPoint>,
    #[cfg(test)]
    rewrite_crash: Option<tests::RewritePoint>,
}

impl WorkerStore {
    #[cfg(test)]
    pub(crate) fn fail_next_write_with_disk_full(&mut self) {
        self.fail_after = Some(tests::AppendPoint::Inbox);
        self.fail_disk_full = true;
    }

    #[cfg(feature = "fault-injection")]
    pub fn with_probe(mut self, probe: crate::fault_injection::StoreProbe) -> Self {
        self.ownership.set_probe(Some(probe.clone()));
        self.probe = Some(probe);
        if self.record_snapshot().is_err() {
            eprintln!("fault injection: initial store snapshot failed");
        }
        self
    }

    #[cfg(feature = "fault-injection")]
    pub fn fault_snapshot(&self) -> Result<crate::fault_injection::StoreSnapshot, StoreError> {
        Ok(crate::fault_injection::StoreSnapshot {
            at: std::time::Instant::now(),
            cursor: self.cj_cursor()?,
            inbox: self
                .inbox
                .read_from(self.inbox.first_seq(), usize::MAX)?
                .into_iter()
                .map(|record| {
                    Command::decode(record.payload.as_slice())
                        .map(|command| crate::fault_injection::CommandTrace::from(&command))
                        .map_err(StoreError::from)
                })
                .collect::<Result<_, _>>()?,
            cj: self
                .cj_records_from(self.cj.first_seq(), usize::MAX)?
                .iter()
                .map(crate::fault_injection::RecordTrace::from)
                .collect(),
            receipt_count: self.receipts.last_seq(),
        })
    }

    #[cfg(feature = "fault-injection")]
    fn record_snapshot(&self) -> Result<(), StoreError> {
        if let Some(probe) = &self.probe {
            probe.record(self.fault_snapshot()?);
        }
        Ok(())
    }

    pub fn open(data_dir: &Path) -> Result<WorkerStore, StoreError> {
        Self::open_inner(
            data_dir,
            #[cfg(feature = "fault-injection")]
            None,
        )
    }

    #[cfg(feature = "fault-injection")]
    pub fn open_with_probe(
        data_dir: &Path,
        probe: crate::fault_injection::StoreProbe,
    ) -> Result<WorkerStore, StoreError> {
        Self::open_inner(data_dir, Some(probe))
    }

    fn open_inner(
        data_dir: &Path,
        #[cfg(feature = "fault-injection")] probe: Option<crate::fault_injection::StoreProbe>,
    ) -> Result<WorkerStore, StoreError> {
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(data_dir)?;
            if fs::metadata(data_dir)?.permissions().mode() & 0o077 != 0 {
                return Err(StoreError::InsecureDataDir);
            }
        }
        #[cfg(feature = "test-seams")]
        let local_history = native::local_history_intact(data_dir);
        let cj = open_journal(&data_dir.join("cj"))?;
        if cj.is_sealed().is_some() {
            return Err(StoreError::CjSealed);
        }
        let cj_open_last_seq = cj.last_seq();
        let inbox = open_local_journal(&data_dir.join("inbox"))?;
        recover_receipts_rewrite(data_dir)?;
        let receipts = open_local_journal(&data_dir.join("receipts"))?;
        for (name, journal) in [("inbox", &inbox), ("receipts", &receipts)] {
            if journal.is_sealed().is_some() {
                return Err(StoreError::LocalSealed(name));
            }
        }
        let disk = load_hub_state(data_dir)?;
        let native_readable =
            disk.hub.floor == ReaderFloorLevel::V4 && disk.witness == Some(ReaderFloorLevel::V4);
        let native_generation = if native_readable {
            disk.hub.restore_generation
        } else {
            None
        };
        let ownership =
            OwnershipStore::open_with_native(&data_dir.join("ownership"), native_generation)?;
        let cancelled_starts = match fs::read_to_string(data_dir.join("cancelled_starts.toml")) {
            Ok(text) => toml::from_str::<CancelledStarts>(&text)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => CancelledStarts::default(),
            Err(error) => return Err(error.into()),
        };
        let hub = disk.hub;
        let mut store = Self {
            #[cfg(feature = "test-seams")]
            opening: Uuid::now_v7(),
            #[cfg(feature = "test-seams")]
            input_lineage: local_history
                .then(|| native::InputLineage::capture(data_dir, inbox.last_seq()))
                .flatten(),
            #[cfg(feature = "fault-injection")]
            probe,
            poisoned: false,
            #[cfg(test)]
            fail_after: None,
            #[cfg(test)]
            fail_disk_full: false,
            #[cfg(test)]
            fail_floor_witness: false,
            #[cfg(test)]
            fail_floor_witness_after_rename: false,
            #[cfg(test)]
            fail_floor_confirm_sync: false,
            data_dir: data_dir.to_path_buf(),
            data_identity: {
                use std::os::unix::fs::MetadataExt;
                let meta = fs::metadata(data_dir)?;
                (meta.dev(), meta.ino())
            },
            cj,
            cj_open_last_seq,
            inbox,
            receipts,
            ownership,
            index: HashMap::new(),
            forgotten: HashMap::new(),
            deferred_native: HashSet::new(),
            hub,
            cancelled_starts,
            #[cfg(test)]
            crash_after: tests::take_open_crash_point(),
            #[cfg(test)]
            rewrite_crash: None,
        };
        #[cfg(feature = "fault-injection")]
        store.ownership.set_probe(store.probe.clone());
        store.reconcile(false)?;
        Ok(store)
    }

    fn reconcile(&mut self, resume_cj: bool) -> Result<(), StoreError> {
        let _lock = if self.hub.floor == ReaderFloorLevel::V4 {
            Some(self.lock_data_dir()?)
        } else {
            None
        };
        let disk = load_hub_state(&self.data_dir)?;

        let mut receipt_history: HashMap<String, ReceiptEntry> = HashMap::new();
        let mut receipt_classes: HashMap<(String, u32), ReceiptClass> = HashMap::new();
        let mut post_store_rejections: HashMap<(String, u32), String> = HashMap::new();
        let mut has_named_evidence = false;
        let mut native_commands = HashSet::new();
        let mut native_rejections = HashMap::new();
        let mut from_seq = self.receipts.first_seq();
        while from_seq <= self.receipts.last_seq() {
            for record in self.receipts.read_from(from_seq, MAX_MESSAGE_BYTES)? {
                let entry: ReceiptEntry = toml::from_str(std::str::from_utf8(&record.payload)?)?;
                validate_receipt_entry(&entry)?;
                if let Some(ReceiptIdentity::Native(assignment)) = &entry.identity {
                    assignment.check_restore_generation(disk.hub.restore_generation)?;
                }
                if let Some(previous) = receipt_history.get(&entry.command_id) {
                    validate_receipt_transition(previous, &entry)?;
                }
                if let Some(identity) = &entry.identity {
                    has_named_evidence = true;
                    if identity.is_native() {
                        native_commands.insert(entry.command_id.clone());
                        if let Some(reason) = &entry.rejection_reason {
                            native_rejections
                                .insert((entry.command_id.clone(), entry.attempt), reason.clone());
                        }
                    }
                }
                receipt_classes.insert((entry.command_id.clone(), entry.attempt), entry.class);
                if let Some(reason) = &entry.post_store_rejection {
                    post_store_rejections
                        .insert((entry.command_id.clone(), entry.attempt), reason.clone());
                }
                receipt_history.insert(entry.command_id.clone(), entry.clone());
                self.remember_receipt(entry);
                from_seq = record.seq + 1;
            }
        }

        let legacy = self
            .index
            .values()
            .any(|entry| !entry.terminal && entry.inbox_seq.is_none());
        let highest = self
            .index
            .values()
            .filter_map(|entry| entry.inbox_seq)
            .max()
            .unwrap_or(0);
        let mut recovery_from = if legacy || !self.forgotten.is_empty() {
            self.inbox.first_seq()
        } else {
            highest.saturating_add(1).max(self.inbox.first_seq())
        };
        let validation_from = self
            .index
            .values()
            .filter(|entry| self.hub.floor >= ReaderFloorLevel::V3 || entry.identity.is_some())
            .filter_map(|entry| entry.inbox_seq)
            .min();
        if let Some(seq) = validation_from {
            recovery_from = recovery_from.min(seq).max(self.inbox.first_seq());
        }

        let mut all_inbox = Vec::new();
        let mut inbox_seqs = HashMap::new();
        let mut inbox_executions = HashMap::new();
        let mut inbox_identities: HashMap<(String, u32), Option<ReceiptIdentity>> = HashMap::new();
        let mut inbox_commands: HashMap<(String, u32), (u64, Command)> = HashMap::new();
        let mut inbox_by_command: HashMap<String, Vec<(u32, Option<ReceiptIdentity>)>> =
            HashMap::new();
        // Даже уже подтверждённый хвост может содержать доказательство,
        // противоречащее квитанции или барьеру. Сверяем его до любых починок.
        let mut from_seq = if self.hub.floor == ReaderFloorLevel::V4 {
            self.inbox.first_seq()
        } else {
            recovery_from
        };
        while from_seq <= self.inbox.last_seq() {
            for record in self.inbox.read_from(from_seq, MAX_MESSAGE_BYTES)? {
                from_seq = record.seq + 1;
                #[cfg(feature = "fault-injection")]
                if let Some(probe) = &self.probe {
                    probe.scan_inbox();
                }
                let cmd = Command::decode(record.payload.as_slice())?;
                let command_id = receipt_id(&cmd.command_id);
                let key = (command_id.clone(), cmd.dispatch_attempt);
                let identity = if named_command_kind(&cmd.kind).is_some() {
                    let Some(assignment) = named_assignment_from_command(&cmd) else {
                        return Err(StoreError::ReaderFloor("invalid named command evidence"));
                    };
                    Some(ReceiptIdentity::from_assignment(&assignment))
                } else if let Some(kind) = NativeCommandKind::from_command(&cmd) {
                    let Some(assignment) = NativeAssignment::from_command(&cmd, kind) else {
                        return Err(StoreError::ReaderFloor("invalid native command evidence"));
                    };
                    assignment.check_restore_generation(disk.hub.restore_generation)?;
                    native_commands.insert(command_id.clone());
                    Some(ReceiptIdentity::Native(Box::new(assignment)))
                } else {
                    None
                };
                if let Some((_, previous_command)) = inbox_commands.get(&key) {
                    if previous_command != &cmd {
                        return Err(StoreError::ReaderFloor("contradictory inbox evidence"));
                    }
                    continue;
                }
                if let Some(previous_identities) = inbox_by_command.get(&command_id) {
                    for (_, previous_identity) in previous_identities {
                        if previous_identity != &identity {
                            return Err(StoreError::ReaderFloor(
                                "contradictory inbox command formats",
                            ));
                        }
                    }
                }
                if identity.is_some() {
                    has_named_evidence = true;
                }
                inbox_commands.insert(key.clone(), (record.seq, cmd.clone()));
                inbox_seqs.insert(key.clone(), record.seq);
                inbox_executions.insert(key.clone(), normalized_execution_id(&cmd.execution_id));
                inbox_identities.insert(key, identity.clone());
                inbox_by_command
                    .entry(command_id)
                    .or_default()
                    .push((cmd.dispatch_attempt, identity));
                all_inbox.push((record.seq, cmd));
            }
        }

        for (command_id, entries) in &inbox_by_command {
            if !self.index.contains_key(command_id) && !self.forgotten.contains_key(command_id) {
                continue;
            }
            let receipt_identity = self
                .index
                .get(command_id)
                .and_then(|entry| entry.identity.as_ref())
                .or_else(|| {
                    self.forgotten
                        .get(command_id)
                        .and_then(|entry| entry.identity.as_ref())
                });
            for (attempt, identity) in entries {
                let consistent = match receipt_identity {
                    Some(ReceiptIdentity::Blocked) => identity
                        .as_ref()
                        .is_some_and(ReceiptIdentity::is_assignment),
                    Some(current) => current.is_assignment() && identity.as_ref() == Some(current),
                    None => identity.is_none(),
                };
                if !consistent {
                    return Err(StoreError::ReaderFloor(match receipt_identity {
                        Some(ReceiptIdentity::Blocked) => {
                            "blocked tombstone contradicts inbox evidence"
                        }
                        Some(_) => "named receipt contradicts inbox evidence",
                        None => "legacy receipt contradicts named inbox evidence",
                    }));
                }
                if let Some(entry) = self.index.get(command_id)
                    && receipt_identity.is_some_and(ReceiptIdentity::is_native)
                    && *attempt > entry.attempt
                    && (entry.terminal || entry.transmitted)
                {
                    return Err(StoreError::ReaderFloor(
                        "closed native receipt contradicts inbox attempt",
                    ));
                }
            }
        }

        for entry in self.index.values().filter(|entry| {
            matches!(entry.identity, Some(ReceiptIdentity::Native(_))) && !entry.terminal
        }) {
            if inbox_seqs.get(&(entry.command_id.clone(), entry.attempt))
                != entry.inbox_seq.as_ref()
            {
                return Err(StoreError::ReaderFloor(
                    "native receipt lacks its inbox record",
                ));
            }
        }

        let mut facts = Vec::new();
        let mut fact_classes: HashMap<(String, u32), ReceiptClass> = HashMap::new();
        let mut mixed_fact_keys = HashSet::new();
        let mut rejected_facts: HashMap<(String, u32), String> = HashMap::new();
        let mut cj_fact_ids = HashSet::new();
        let mut transmitted = HashSet::new();
        let mut native_transmissions = Vec::new();
        let mut closed_go_operations = HashSet::new();
        let mut cancelled_starts = Vec::new();
        let mut owner_lost = Vec::new();
        let mut from_seq = self.cj.first_seq();
        while from_seq <= self.cj.last_seq() {
            for record in self.cj.read_from(from_seq, MAX_MESSAGE_BYTES)? {
                from_seq = record.seq + 1;
                match RecordBody::decode(record.payload.as_slice())?.body {
                    Some(record_body::Body::ExecutionState(fact)) => {
                        if fact.state == "stopped" && fact.outcome == "start_cancelled" {
                            cancelled_starts
                                .push((Uuid::parse_str(&fact.execution_id)?, fact.generation));
                        }
                        if fact.state == "owner_lost" && record.seq <= self.cj.acked_seq() {
                            owner_lost.push((fact.execution_id, record.seq));
                        }
                    }
                    Some(record_body::Body::CommandStored(fact)) => {
                        let command_id = receipt_id(&fact.command_id);
                        let key = (command_id.clone(), fact.dispatch_attempt);
                        cj_fact_ids.insert(command_id.clone());
                        match fact_classes.get(&key) {
                            Some(ReceiptClass::Rejected) => {
                                return Err(StoreError::ReaderFloor(
                                    "mixed stored and rejected CJ facts",
                                ));
                            }
                            Some(ReceiptClass::Stored) => {}
                            None => {
                                fact_classes.insert(key, ReceiptClass::Stored);
                                facts.push((
                                    command_id,
                                    fact.dispatch_attempt,
                                    ReceiptClass::Stored,
                                ));
                            }
                        }
                    }
                    Some(record_body::Body::CommandRejected(fact)) => {
                        let command_id = receipt_id(&fact.command_id);
                        let key = (command_id.clone(), fact.dispatch_attempt);
                        cj_fact_ids.insert(command_id.clone());
                        if let Some(existing_reason) = rejected_facts.get(&key) {
                            if existing_reason != &fact.reason {
                                return Err(StoreError::ReaderFloor(
                                    "conflicting rejected CJ facts",
                                ));
                            }
                        } else {
                            rejected_facts.insert(key.clone(), fact.reason.clone());
                        }
                        match fact_classes.get(&key) {
                            Some(ReceiptClass::Stored) => {
                                mixed_fact_keys.insert(key);
                            }
                            Some(ReceiptClass::Rejected) => {}
                            None => {
                                fact_classes.insert(key, ReceiptClass::Rejected);
                                facts.push((
                                    command_id,
                                    fact.dispatch_attempt,
                                    ReceiptClass::Rejected,
                                ));
                            }
                        }
                    }
                    Some(record_body::Body::TransmissionStarted(fact)) => {
                        let command_id = receipt_id(&fact.command_id);
                        if native_commands.contains(&command_id) {
                            native_transmissions.push((command_id.clone(), fact.dispatch_attempt));
                        }
                        transmitted.insert(command_id);
                    }
                    Some(body) => {
                        if let Some((id, attempt)) = delivery_outcome_key(&body)
                            && !self.is_native_local_cancel_loss(&body)
                            && self.index.get(id).is_some_and(|entry| {
                                !entry.terminal
                                    && entry.attempt == attempt
                                    && entry
                                        .identity
                                        .as_ref()
                                        .is_some_and(ReceiptIdentity::is_assignment)
                            })
                        {
                            closed_go_operations.insert((id.to_owned(), attempt));
                        }
                    }
                    None => {}
                }
            }
        }

        for (command_id, attempt) in &native_transmissions {
            if self.forgotten.contains_key(command_id) {
                continue;
            }
            self.check_native_transmission(command_id, *attempt)?;
            if inbox_by_command
                .get(command_id)
                .is_some_and(|entries| entries.iter().any(|(incoming, _)| incoming > attempt))
            {
                return Err(StoreError::ReaderFloor(
                    "native inbox attempt advanced after transmission",
                ));
            }
        }

        let command_has_named_evidence =
            |command_id: &str,
             index: &HashMap<String, ReceiptEntry>,
             forgotten: &HashMap<String, ReceiptEntry>,
             inbox_by_command: &HashMap<String, Vec<(u32, Option<ReceiptIdentity>)>>| {
                let receipt_named = index
                    .get(command_id)
                    .and_then(|entry| entry.identity.as_ref())
                    .or_else(|| {
                        forgotten
                            .get(command_id)
                            .and_then(|entry| entry.identity.as_ref())
                    })
                    .is_some();
                let inbox_named = inbox_by_command
                    .get(command_id)
                    .is_some_and(|entries| entries.iter().any(|(_, identity)| identity.is_some()));
                receipt_named || inbox_named
            };

        for key in &mixed_fact_keys {
            let named =
                command_has_named_evidence(&key.0, &self.index, &self.forgotten, &inbox_by_command);
            let legacy_stored_receipt =
                !named && receipt_classes.get(key) == Some(&ReceiptClass::Stored);
            let marked_post_store_rejection = post_store_rejections
                .get(key)
                .is_some_and(|reason| rejected_facts.get(key) == Some(reason));
            let blocked = self.hub.floor == ReaderFloorLevel::V4
                && self
                    .known_identity(&key.0)
                    .is_some_and(ReceiptIdentity::is_blocked);
            if !legacy_stored_receipt && !marked_post_store_rejection && !blocked {
                return Err(StoreError::ReaderFloor(
                    "mixed stored and rejected CJ facts",
                ));
            }
        }
        for ((command_id, _), reason) in &rejected_facts {
            if command_has_named_evidence(
                command_id,
                &self.index,
                &self.forgotten,
                &inbox_by_command,
            ) && !if native_commands.contains(command_id)
                || (self.hub.floor == ReaderFloorLevel::V4
                    && self
                        .known_identity(command_id)
                        .is_some_and(ReceiptIdentity::is_blocked))
            {
                canterlot_proto::go_native_execution::valid_native_rejection_reason(reason)
            } else {
                valid_named_rejection_reason(reason)
            } {
                return Err(StoreError::ReaderFloor("invalid named rejection reason"));
            }
        }
        for (key, reason) in &native_rejections {
            if rejected_facts.get(key).is_some_and(|fact| fact != reason) {
                return Err(StoreError::ReaderFloor(
                    "native rejection reason contradicts CJ",
                ));
            }
        }
        for ((command_id, attempt), class) in &fact_classes {
            if self.forgotten.contains_key(command_id) {
                continue;
            }
            let key = (command_id.clone(), *attempt);
            let named = command_has_named_evidence(
                command_id,
                &self.index,
                &self.forgotten,
                &inbox_by_command,
            );
            let post_store_rejected = *class == ReceiptClass::Rejected
                && receipt_classes.get(&key) == Some(&ReceiptClass::Stored)
                && post_store_rejections
                    .get(&key)
                    .is_some_and(|reason| rejected_facts.get(&key) == Some(reason));
            if named
                && let Some(receipt_class) = receipt_classes.get(&key)
                && receipt_class != class
                && !post_store_rejected
            {
                return Err(StoreError::ReaderFloor(
                    "receipt contradicts CJ command fact",
                ));
            }
            if native_commands.contains(command_id)
                && self.index.get(command_id).is_some_and(|entry| {
                    *attempt > entry.attempt && (entry.terminal || entry.transmitted)
                })
            {
                return Err(StoreError::ReaderFloor(
                    "closed native receipt contradicts CJ attempt",
                ));
            }
            let needs_recovery = self
                .index
                .get(command_id)
                .is_none_or(|entry| entry.attempt < *attempt);
            if !needs_recovery {
                continue;
            }
            match class {
                ReceiptClass::Stored => {
                    if let Some(Some(_)) = inbox_identities.get(&key) {
                        // Запись inbox с назначением даёт доказательство квитанции.
                    } else if named {
                        return Err(StoreError::ReaderFloor(
                            "named stored CJ evidence lacks inbox",
                        ));
                    }
                }
                ReceiptClass::Rejected => {
                    if named {
                        return Err(StoreError::ReaderFloor("named rejection proof missing"));
                    }
                }
            }
        }

        let mut pending_plans = Vec::new();
        for entry in self.index.values().filter(|entry| entry.pending_rejection) {
            let Some(reason) = entry.rejection_reason.clone() else {
                return Err(StoreError::ReaderFloor("named rejection reason missing"));
            };
            if !entry
                .identity
                .as_ref()
                .is_some_and(|identity| identity.valid_rejection_reason(&reason))
            {
                return Err(StoreError::ReaderFloor("invalid named rejection reason"));
            }
            let key = (entry.command_id.clone(), entry.attempt);
            if fact_classes.get(&key) == Some(&ReceiptClass::Stored) {
                return Err(StoreError::ReaderFloor(
                    "named rejection contradicts stored CJ",
                ));
            }
            if let Some(existing_reason) = rejected_facts.get(&key)
                && existing_reason != &reason
            {
                return Err(StoreError::ReaderFloor(
                    "named rejection reason contradicts CJ",
                ));
            }
            pending_plans.push((entry.clone(), reason));
        }

        let mut pending_post_store_plans = Vec::new();
        for entry in self
            .index
            .values()
            .filter(|entry| entry.pending_post_store_rejection)
        {
            let Some(reason) = entry.post_store_rejection.clone() else {
                return Err(StoreError::ReaderFloor(
                    "named post-store rejection reason missing",
                ));
            };
            if !entry
                .identity
                .as_ref()
                .is_some_and(|identity| identity.valid_rejection_reason(&reason))
            {
                return Err(StoreError::ReaderFloor("invalid named rejection reason"));
            }
            let key = (entry.command_id.clone(), entry.attempt);
            let native_stored_compacted = entry
                .identity
                .as_ref()
                .is_some_and(ReceiptIdentity::is_native)
                && self.cj.first_seq() > 1;
            if fact_classes.get(&key) != Some(&ReceiptClass::Stored) && !native_stored_compacted {
                return Err(StoreError::ReaderFloor(
                    "named post-store rejection lacks stored CJ",
                ));
            }
            if let Some(existing_reason) = rejected_facts.get(&key)
                && existing_reason != &reason
            {
                return Err(StoreError::ReaderFloor(
                    "named post-store rejection reason contradicts CJ",
                ));
            }
            pending_post_store_plans.push((entry.clone(), reason));
        }

        for owner in self.ownership.native_records() {
            if let Some(binding) = &owner.go_native_binding {
                check_native_restore_generation(binding, disk.hub.restore_generation)?;
            }
            let mut starts = self
                .index
                .values()
                .filter_map(|entry| match &entry.identity {
                    Some(ReceiptIdentity::Native(assignment))
                        if assignment.kind == NativeCommandKind::Start
                            && assignment.execution_id == owner.execution_id
                            && entry.post_store_rejection.is_none() =>
                    {
                        Some(assignment)
                    }
                    _ => None,
                })
                .peekable();
            if starts.peek().is_some()
                && !starts.any(|assignment| assignment.matches_ownership(owner))
            {
                return Err(StoreError::ReaderFloor(
                    "native ownership contradicts its start receipt",
                ));
            }
        }
        let required_floor = if !native_commands.is_empty() || self.ownership.has_native() {
            Some(ReaderFloorLevel::V4)
        } else if has_named_evidence {
            Some(ReaderFloorLevel::V3)
        } else {
            None
        };
        if let Some(required) = required_floor {
            if self.hub.floor < required
                || disk.hub.floor != self.hub.floor
                || disk.witness.is_none_or(|witness| witness < required)
                || disk.hub.restore_generation != self.hub.restore_generation
            {
                return Err(StoreError::ReaderFloor(match required {
                    ReaderFloorLevel::V4 => "native evidence requires durable floor four",
                    _ => "named evidence requires durable floor three",
                }));
            }
            match fs::symlink_metadata(self.data_dir.join(READER_ROLLBACK_INTENT)) {
                Ok(_) => return Err(StoreError::ReaderFloorBlocked),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }

        if required_floor == Some(ReaderFloorLevel::V4) {
            sync_data_dir(&self.data_dir)?;
            self.hub.floor_witness_synced = Some(ReaderFloorLevel::V4);
        }

        // Если поколение или другие доказательства разошлись, точка обрыва
        // остаётся на диске вместе с командами, которые ожидают сверки.
        if resume_cj {
            self.cj.resolve_truncation(TruncationDecision::Resume)?;
        }

        for (id, generation) in cancelled_starts {
            self.remember_cancelled_start_uuid(id, generation)?;
        }
        for (execution, seq) in owner_lost {
            self.retire_owner_lost(&execution, seq)?;
        }

        if self.cj.truncated_from().is_none() {
            for (mut entry, reason) in pending_plans {
                let key = (entry.command_id.clone(), entry.attempt);
                if !rejected_facts.contains_key(&key) {
                    self.cj.append(
                        &RecordBody {
                            body: Some(record_body::Body::CommandRejected(CommandRejected {
                                command_id: entry.command_id.clone(),
                                dispatch_attempt: entry.attempt,
                                reason: reason.clone(),
                            })),
                        }
                        .encode_to_vec(),
                    )?;
                    self.append_boundary(AppendBoundary::Cj)?;
                    rejected_facts.insert(key.clone(), reason);
                    fact_classes.insert(key, ReceiptClass::Rejected);
                }
                entry.pending_rejection = false;
                if !entry
                    .identity
                    .as_ref()
                    .is_some_and(ReceiptIdentity::is_native)
                {
                    entry.rejection_reason = None;
                }
                self.append_receipt(entry)?;
            }
            for (mut entry, reason) in pending_post_store_plans {
                let key = (entry.command_id.clone(), entry.attempt);
                if !rejected_facts.contains_key(&key) {
                    self.cj.append(
                        &RecordBody {
                            body: Some(record_body::Body::CommandRejected(CommandRejected {
                                command_id: entry.command_id.clone(),
                                dispatch_attempt: entry.attempt,
                                reason: reason.clone(),
                            })),
                        }
                        .encode_to_vec(),
                    )?;
                    self.append_boundary(AppendBoundary::Cj)?;
                    rejected_facts.insert(key.clone(), reason);
                    fact_classes.insert(key, ReceiptClass::Rejected);
                }
                entry.pending_post_store_rejection = false;
                self.append_receipt(entry)?;
            }
        }

        for (command_id, attempt, class) in facts {
            if self.forgotten.contains_key(&command_id) {
                continue;
            }
            if self
                .index
                .get(&command_id)
                .is_none_or(|entry| entry.attempt < attempt)
            {
                let key = (command_id.clone(), attempt);
                let identity = match class {
                    ReceiptClass::Stored => inbox_identities.get(&key).cloned().flatten(),
                    ReceiptClass::Rejected => None,
                };
                let inbox_seq = if class == ReceiptClass::Stored {
                    inbox_seqs.get(&key).copied()
                } else {
                    self.index
                        .get(&command_id)
                        .and_then(|entry| entry.inbox_seq)
                };
                let was_transmitted = transmitted.contains(&command_id)
                    || self
                        .index
                        .get(&command_id)
                        .is_some_and(|entry| entry.transmitted);
                let terminal = class == ReceiptClass::Rejected;
                let pilot_v1 = self.pilot_marker(&command_id, attempt).exists();
                let execution_id = match &identity {
                    Some(ReceiptIdentity::Named(assignment)) => {
                        Some(assignment.execution_id.clone())
                    }
                    _ => self
                        .index
                        .get(&command_id)
                        .and_then(|entry| entry.execution_id.clone())
                        .or_else(|| inbox_executions.get(&key).cloned().flatten()),
                };
                self.append_receipt(ReceiptEntry {
                    command_id,
                    attempt,
                    class,
                    inbox_seq,
                    terminal,
                    transmitted: was_transmitted,
                    pilot_v1,
                    execution_id,
                    forgotten: false,
                    identity,
                    pending_rejection: false,
                    rejection_reason: None,
                    post_store_rejection: None,
                    native_handoff: false,
                    native_input_control: NativeInputControlOutcome::default(),
                    native_start_unissued: false,
                    pending_post_store_rejection: false,
                })?;
            }
        }

        let pending: Vec<(u64, Command)> = all_inbox
            .into_iter()
            .filter(|(seq, cmd)| {
                *seq >= recovery_from || NativeCommandKind::from_command(cmd).is_some()
            })
            .collect();
        self.deferred_native.clear();
        let awaiting_cj = self.cj.truncated_from().is_some();
        for (inbox_seq, cmd) in pending {
            let command_id = receipt_id(&cmd.command_id);
            if self.forgotten.contains_key(&command_id) {
                continue;
            }
            let key = (command_id.clone(), cmd.dispatch_attempt);
            let inbox_identity = inbox_identities.get(&key).cloned().flatten();
            if awaiting_cj {
                if inbox_identity
                    .as_ref()
                    .is_some_and(ReceiptIdentity::is_native)
                    && self
                        .index
                        .get(&command_id)
                        .is_none_or(|entry| entry.attempt < cmd.dispatch_attempt)
                {
                    self.deferred_native.insert(command_id);
                }
                continue;
            }
            if self
                .index
                .get(&command_id)
                .is_none_or(|entry| entry.attempt < cmd.dispatch_attempt)
            {
                self.append_stored_fact(&cmd)?;
                let pilot_v1 = self
                    .pilot_marker(&command_id, cmd.dispatch_attempt)
                    .exists();
                self.append_receipt(ReceiptEntry {
                    transmitted: transmitted.contains(&command_id),
                    pilot_v1,
                    command_id,
                    attempt: cmd.dispatch_attempt,
                    class: ReceiptClass::Stored,
                    inbox_seq: Some(inbox_seq),
                    terminal: false,
                    execution_id: normalized_execution_id(&cmd.execution_id),
                    forgotten: false,
                    identity: inbox_identity,
                    pending_rejection: false,
                    rejection_reason: None,
                    post_store_rejection: None,
                    native_handoff: false,
                    native_input_control: NativeInputControlOutcome::default(),
                    native_start_unissued: false,
                    pending_post_store_rejection: false,
                })?;
            } else if let Some(entry) = self.index.get(&command_id)
                && entry.attempt == cmd.dispatch_attempt
                && entry.class == ReceiptClass::Stored
                && entry.inbox_seq.is_none()
            {
                let mut entry = entry.clone();
                entry.inbox_seq = Some(inbox_seq);
                self.append_receipt(entry)?;
            }
        }
        let legacy_rejected: Vec<_> = self
            .index
            .values()
            .filter(|entry| {
                entry.class == ReceiptClass::Rejected && !entry.terminal && entry.identity.is_none()
            })
            .cloned()
            .collect();
        for mut entry in legacy_rejected {
            entry.terminal = true;
            self.append_receipt(entry)?;
        }
        for command_id in transmitted {
            self.record_transmission(&command_id)?;
        }
        if awaiting_cj {
            // Отложенный inbox может ещё не иметь квитанции. Вместе с ним
            // сохраняем маркеры вложений и надгробия до решения по CJ.
            return Ok(());
        }
        closed_go_operations.extend(
            self.index
                .values()
                .filter(|entry| {
                    !entry.terminal
                        && (entry.native_input_control.prevented
                            || entry.native_input_control.input_rejected)
                })
                .map(|entry| (entry.command_id.clone(), entry.attempt)),
        );
        for (command_id, attempt) in closed_go_operations {
            if let Some(entry) = self.index.get(&command_id)
                && entry.attempt == attempt
                && !entry.terminal
            {
                let mut entry = entry.clone();
                entry.terminal = true;
                self.append_receipt(entry)?;
            }
        }
        let inbox_ids: HashSet<String> = inbox_seqs
            .keys()
            .map(|(command_id, _)| command_id.clone())
            .collect();
        let fact_ids = cj_fact_ids;
        let before = self.forgotten.len();
        self.forgotten.retain(|command_id, entry| {
            entry
                .identity
                .as_ref()
                .is_some_and(ReceiptIdentity::is_blocked)
                || fact_ids.contains(command_id)
                || inbox_ids.contains(command_id)
        });
        if self.forgotten.len() != before {
            // `CJ` и inbox больше не помнят эти команды: старые надгробия уходят с диска,
            // а именованные blocked-надгробия остаются навсегда.
            let survivors: Vec<ReceiptEntry> = self
                .index
                .values()
                .cloned()
                .chain(self.forgotten.values().cloned())
                .collect();
            self.rewrite_receipts(&survivors)?;
        }
        self.release_inbox()?;
        for entry in fs::read_dir(&self.data_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if name
                .to_str()
                .is_some_and(|name| name.starts_with(".pilot-") && name.ends_with(".mark"))
            {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    fn append_receipt(&mut self, entry: ReceiptEntry) -> Result<(), StoreError> {
        self.receipts.append(toml::to_string(&entry)?.as_bytes())?;
        self.append_boundary(AppendBoundary::Receipt)?;
        self.remember_receipt(entry);
        Ok(())
    }

    fn remember_receipt(&mut self, entry: ReceiptEntry) {
        if entry.forgotten {
            self.index.remove(&entry.command_id);
            self.forgotten.insert(entry.command_id.clone(), entry);
        } else {
            self.forgotten.remove(&entry.command_id);
            self.index.insert(entry.command_id.clone(), entry);
        }
    }

    /// Надгробие удалённой квитанции: команда больше не дубликат, но сверка не создаст
    /// квитанцию заново, пока `CJ` или inbox помнят её.
    fn forgotten_receipt(command_id: &str, attempt: u32, blocked: bool) -> ReceiptEntry {
        ReceiptEntry {
            command_id: command_id.to_owned(),
            attempt,
            class: ReceiptClass::Stored,
            inbox_seq: None,
            terminal: true,
            transmitted: false,
            pilot_v1: false,
            execution_id: None,
            forgotten: true,
            identity: blocked.then(ReceiptIdentity::from_blocked),
            pending_rejection: false,
            rejection_reason: None,
            post_store_rejection: None,
            native_handoff: false,
            native_input_control: NativeInputControlOutcome::default(),
            native_start_unissued: false,
            pending_post_store_rejection: false,
        }
    }

    fn ensure_open(&self) -> Result<(), StoreError> {
        if self.poisoned || self.ownership.is_poisoned() {
            Err(StoreError::NeedsReopen)
        } else {
            Ok(())
        }
    }

    pub fn cj_journal_id(&self) -> Result<Uuid, StoreError> {
        self.ensure_open()?;
        Ok(self.cj.id().0)
    }

    pub fn accept_command(&mut self, cmd: &Command) -> Result<Accept, StoreError> {
        self.accept_command_with_pilot(cmd, false)
    }

    fn known_identity(&self, command_id: &str) -> Option<&ReceiptIdentity> {
        self.index
            .get(command_id)
            .and_then(|entry| entry.identity.as_ref())
            .or_else(|| {
                self.forgotten
                    .get(command_id)
                    .and_then(|entry| entry.identity.as_ref())
            })
    }

    /// Общий отказ нативной команде Go: известный ID любого вида, попытки и
    /// забытости не получает новой записи, а свежий ID — только отрицательный
    /// факт CJ без inbox, `CommandStored` и побочных действий.
    fn refuse_native_command(
        &mut self,
        cmd: &Command,
        capability_negotiated: bool,
    ) -> Result<Accept, StoreError> {
        if !canonical_non_nil_uuid(&cmd.command_id) {
            tracing::warn!(error_kind = "invalid_command_id", "command dropped");
            return Ok(Accept::DroppedInvalidId);
        }
        let command_id = cmd.command_id.clone();
        if self.index.contains_key(&command_id)
            || self.forgotten.contains_key(&command_id)
            || self.deferred_native.contains(&command_id)
        {
            return Ok(Accept::Collision);
        }
        let reason = if capability_negotiated {
            "unsupported_command"
        } else {
            "capability_missing"
        };
        if self.hub.floor == ReaderFloorLevel::V4 {
            let _lock = self.lock_data_dir()?;
            self.check_go_admission_ready(ReaderFloorLevel::V4)?;
            self.check_native_cj_writable()?;
            let kind = NativeCommandKind::from_command(cmd)
                .expect("native refusal requires a native command");
            let result = self.reject_named_command(
                cmd,
                command_id,
                reason,
                ReceiptIdentity::NativeRejected(kind),
            );
            if let Err(error) = &result
                && !matches!(error, StoreError::Journal(JournalError::Truncated { .. }))
            {
                self.poisoned = true;
            }
            return result;
        }
        self.reject_command(cmd, command_id, reason)
    }

    /// Нативная команда Go не получает положительной квитанции inbox в этом срезе:
    /// без согласованной возможности отказ `capability_missing`, с ней — явное
    /// `unsupported_command`, пока нет получателя и отправки. Запись только в CJ,
    /// без inbox и `CommandStored`; известный ID остаётся нетронутым.
    pub fn accept_native_command(
        &mut self,
        cmd: &Command,
        capability_negotiated: bool,
    ) -> Result<Accept, StoreError> {
        self.ensure_open()?;
        if !canterlot_proto::go_native_execution::is_native_command(cmd) {
            return self.accept_command_with_pilot(cmd, false);
        }
        self.refuse_native_command(cmd, capability_negotiated)
    }

    pub fn accept_command_with_pilot(
        &mut self,
        cmd: &Command,
        pilot_v1: bool,
    ) -> Result<Accept, StoreError> {
        self.ensure_open()?;
        let Ok(id) = Uuid::parse_str(&cmd.command_id) else {
            tracing::warn!(error_kind = "invalid_command_id", "command dropped");
            return Ok(Accept::DroppedInvalidId);
        };
        let command_id = id.to_string();
        if canterlot_proto::go_native_execution::is_native_command(cmd) {
            return self.refuse_native_command(cmd, true);
        }
        let named_go = matches!(
            cmd.kind,
            Some(command::Kind::GoStart(_) | command::Kind::GoInput(_) | command::Kind::GoSteer(_))
        );
        // Именованная команда с уже известным ID не становится ни дубликатом,
        // ни устаревшей попыткой и не переписывает прежнюю квитанцию.
        if named_go
            && (self.index.contains_key(&command_id) || self.forgotten.contains_key(&command_id))
        {
            return Ok(Accept::Collision);
        }
        // Прежний путь тоже не переписывает закреплённое назначение.
        if self.deferred_native.contains(&command_id)
            || (!named_go && self.known_identity(&command_id).is_some())
        {
            return Ok(Accept::Collision);
        }
        let previous = self.index.get(&command_id);
        if let Some(entry) = previous
            && cmd.dispatch_attempt <= entry.attempt
        {
            #[cfg(feature = "fault-injection")]
            {
                if let Some(probe) = &self.probe {
                    probe.duplicate();
                }
                self.record_snapshot()?;
            }
            return Ok(if cmd.dispatch_attempt == entry.attempt {
                Accept::Duplicate
            } else {
                Accept::Stale
            });
        }
        let redelivered = previous.is_some();
        let reason = if previous.is_some_and(|entry| entry.transmitted) {
            Some("already_transmitted")
        } else if named_go
            || matches!(
                cmd.kind,
                Some(command::Kind::GuardedStart(_) | command::Kind::GuardedInput(_))
            )
        {
            // Защищённые и именованные команды пока не поддерживаются: отклоняются
            // ровно как неподдержанные, до inbox и независимо от привязки внутри.
            Some("unsupported_command")
        } else if limits::check_deliver_input(cmd).is_err() {
            Some("resource_limit")
        } else if cmd.kind.is_none() {
            Some("unsupported_command")
        } else {
            None
        };
        let result = if let Some(reason) = reason {
            self.reject_command(cmd, command_id, reason)
        } else {
            self.append_command(cmd, command_id, redelivered, pilot_v1, None)
        };
        if let Err(error) = &result
            && !matches!(error, StoreError::Journal(JournalError::Truncated { .. }))
        {
            self.poisoned = true;
        }
        #[cfg(feature = "fault-injection")]
        if result.is_ok() {
            self.record_snapshot()?;
        }
        result
    }

    fn check_go_admission_ready(&self, minimum: ReaderFloorLevel) -> Result<(), StoreError> {
        if self.hub.floor < minimum
            || self
                .hub
                .floor_witness_synced
                .is_none_or(|witness| witness < minimum)
        {
            return Err(StoreError::ReaderFloor(
                "Go admission requires a confirmed reader floor",
            ));
        }
        match fs::symlink_metadata(self.data_dir.join(READER_ROLLBACK_INTENT)) {
            Ok(_) => return Err(StoreError::ReaderFloorBlocked),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let disk = load_hub_state(&self.data_dir)?;
        self.check_disk_transition(&disk.hub)?;
        if disk.hub.floor != self.hub.floor || disk.witness != self.hub.floor_witness_synced {
            return Err(StoreError::ReaderFloor(
                "Go admission requires a durable reader floor",
            ));
        }
        Ok(())
    }

    fn check_named_admission_ready(&self) -> Result<(), StoreError> {
        self.check_go_admission_ready(ReaderFloorLevel::V3)
            .map_err(|error| match error {
                StoreError::ReaderFloor("Go admission requires a confirmed reader floor") => {
                    StoreError::ReaderFloor("named admission requires confirmed floor three")
                }
                StoreError::ReaderFloor("Go admission requires a durable reader floor") => {
                    StoreError::ReaderFloor("named admission requires durable floor three")
                }
                other => other,
            })
    }

    #[doc(hidden)]
    pub fn accept_native_command_authorized(
        &mut self,
        cmd: &Command,
        authorization: NativeGoAdmissionAuthorized,
        pilot_v1: bool,
    ) -> Result<Accept, StoreError> {
        self.ensure_open()?;
        let _lock = self.lock_data_dir()?;
        self.check_native_admission(authorization)?;
        self.check_native_cj_writable()?;
        let result = self.accept_native_command_authorized_inner(cmd, pilot_v1);
        if let Err(error) = &result
            && !matches!(error, StoreError::Journal(JournalError::Truncated { .. }))
        {
            self.poisoned = true;
        }
        #[cfg(feature = "fault-injection")]
        if result.is_ok() {
            self.record_snapshot()?;
        }
        result
    }

    pub(crate) fn admit_native_input_offer(
        &mut self,
        command: &Command,
        journal: Uuid,
        authorization: NativeGoAdmissionAuthorized,
        pilot: bool,
    ) -> Result<bool, StoreError> {
        if !self.native_input_owner_current(command, journal)
            || self.delivery_is_closed(&command.command_id, command.dispatch_attempt)?
        {
            return Ok(false);
        }
        // Новое предложение не меняет попытку. Старую квитанцию можно
        // использовать только вместе с её неизменённым содержимым.
        if self.index.contains_key(&receipt_id(&command.command_id))
            || self
                .forgotten
                .contains_key(&receipt_id(&command.command_id))
        {
            return self.native_dispatch_allowed(command, authorization);
        }
        Ok(matches!(
            self.accept_native_command_authorized(command, authorization, pilot)?,
            Accept::Stored { .. }
        ))
    }

    pub(crate) fn native_input_owner_current(&self, command: &Command, journal: Uuid) -> bool {
        let Some(command::Kind::GoNativeInput(operation)) = &command.kind else {
            return false;
        };
        let (Ok(execution), Some(binding), Some(input)) = (
            Uuid::parse_str(&command.execution_id),
            operation.binding.as_ref(),
            operation.input.as_ref(),
        ) else {
            return false;
        };
        self.ownership.get(execution).is_some_and(|owner| {
            owner.phase == canterlot_proto::worker::ipc::OwnershipPhase::Attached as i32
                && owner.generation == command.execution_generation
                && owner.conversation_id == input.conversation_id
                && owner.sj_journal_id == journal.to_string()
                && owner.go_native_binding.as_ref().is_some_and(|active| {
                    canterlot_proto::go_native_execution::same_native_execution_identity(
                        active, binding,
                    )
                })
        })
    }

    fn check_native_cj_writable(&self) -> Result<(), StoreError> {
        if self.cj.is_sealed().is_some() {
            return Err(StoreError::CjSealed);
        }
        if let Some(last_seq) = self.cj.truncated_from() {
            return Err(JournalError::Truncated { last_seq }.into());
        }
        Ok(())
    }

    fn check_native_admission(
        &self,
        authorization: NativeGoAdmissionAuthorized,
    ) -> Result<(), StoreError> {
        if authorization.journal != self.cj.id()
            || Some(authorization.restore_generation) != self.hub.restore_generation
        {
            return Err(StoreError::ReaderFloor(
                "native authorization belongs to another store",
            ));
        }
        self.check_go_admission_ready(ReaderFloorLevel::V4)
    }

    fn accept_native_command_authorized_inner(
        &mut self,
        cmd: &Command,
        pilot_v1: bool,
    ) -> Result<Accept, StoreError> {
        if !canonical_non_nil_uuid(&cmd.command_id) {
            return Ok(Accept::DroppedInvalidId);
        }
        let Some(kind) = NativeCommandKind::from_command(cmd) else {
            return Err(StoreError::ReaderFloor(
                "native admission requires a native command",
            ));
        };
        let command_id = cmd.command_id.clone();
        let assignment = NativeAssignment::from_command(cmd, kind);
        let previous = self.index.get(&command_id);
        if self.forgotten.contains_key(&command_id) {
            return Ok(Accept::Collision);
        }
        if let Some(entry) = previous {
            if !matches!(
                (&entry.identity, &assignment),
                (Some(ReceiptIdentity::Native(existing)), Some(incoming)) if existing.as_ref() == incoming
            ) {
                return Ok(Accept::Collision);
            }
            if let Some(mut original) = self.inbox_command(&command_id, entry.attempt)? {
                original.dispatch_attempt = cmd.dispatch_attempt;
                if original != *cmd {
                    return Ok(Accept::Collision);
                }
            }
            if cmd.dispatch_attempt <= entry.attempt {
                return Ok(if cmd.dispatch_attempt == entry.attempt {
                    Accept::Duplicate
                } else {
                    Accept::Stale
                });
            }
            if entry.transmitted || entry.terminal {
                return Ok(Accept::NativeRetryBlocked {
                    reason: if entry.transmitted {
                        "already_transmitted"
                    } else {
                        "already_terminal"
                    },
                });
            }
            if entry.native_handoff {
                return Ok(Accept::NativeRetryBlocked {
                    reason: "local_native_busy",
                });
            }
        }
        let redelivered = previous.is_some();
        let Some(assignment) = assignment else {
            return self.reject_named_command(
                cmd,
                command_id,
                "unsupported_command",
                ReceiptIdentity::NativeRejected(kind),
            );
        };
        let binding = assignment
            .valid_binding()
            .expect("validated native binding");
        if Some(Uuid::parse_str(&binding.restore_generation)?) != self.hub.restore_generation {
            if redelivered {
                return Ok(Accept::Collision);
            }
            return self.reject_named_command(
                cmd,
                command_id,
                "local_native_restore_mismatch",
                ReceiptIdentity::NativeRejected(kind),
            );
        }
        self.append_command(
            cmd,
            command_id,
            redelivered,
            pilot_v1,
            Some(ReceiptIdentity::Native(Box::new(assignment))),
        )
    }

    /// Приватный путь именованного допуска: требует явного разрешения и
    /// подтверждённого барьера третьей версии. Боевые входы пока его не вызывают.
    #[doc(hidden)]
    pub fn accept_named_command_authorized(
        &mut self,
        cmd: &Command,
        authorization: NamedGoAdmissionAuthorized,
    ) -> Result<Accept, StoreError> {
        authorization.consume();
        self.ensure_open()?;
        if canterlot_proto::go_native_execution::is_native_command(cmd) {
            return self.refuse_native_command(cmd, true);
        }
        let _lock = self.lock_data_dir()?;
        self.check_named_admission_ready()?;
        let result = self.accept_named_command_authorized_inner(cmd);
        if let Err(error) = &result
            && !matches!(error, StoreError::Journal(JournalError::Truncated { .. }))
        {
            self.poisoned = true;
        }
        #[cfg(feature = "fault-injection")]
        if result.is_ok() {
            self.record_snapshot()?;
        }
        result
    }

    fn accept_named_command_authorized_inner(
        &mut self,
        cmd: &Command,
    ) -> Result<Accept, StoreError> {
        let Ok(id) = Uuid::parse_str(&cmd.command_id) else {
            tracing::warn!(error_kind = "invalid_command_id", "command dropped");
            return Ok(Accept::DroppedInvalidId);
        };
        if id.is_nil() {
            tracing::warn!(error_kind = "invalid_command_id", "command dropped");
            return Ok(Accept::DroppedInvalidId);
        }
        let command_id = id.to_string();
        let Some(kind) = named_command_kind(&cmd.kind) else {
            return Err(StoreError::ReaderFloor(
                "named admission requires a named command",
            ));
        };
        let assignment = named_assignment_from_command(cmd);
        let known = self.index.contains_key(&command_id)
            || self.forgotten.contains_key(&command_id)
            || self.deferred_native.contains(&command_id);
        if known {
            let existing_identity = self
                .index
                .get(&command_id)
                .and_then(|entry| entry.identity.as_ref())
                .or_else(|| {
                    self.forgotten
                        .get(&command_id)
                        .and_then(|entry| entry.identity.as_ref())
                });
            let matches = match (existing_identity, assignment.as_ref()) {
                (Some(existing), Some(incoming)) => existing.matches_assignment(incoming),
                _ => false,
            };
            if !matches {
                return Ok(Accept::Collision);
            }
        }
        let previous = self.index.get(&command_id);
        if let Some(entry) = previous
            && cmd.dispatch_attempt <= entry.attempt
        {
            #[cfg(feature = "fault-injection")]
            {
                if let Some(probe) = &self.probe {
                    probe.duplicate();
                }
                self.record_snapshot()?;
            }
            return Ok(if cmd.dispatch_attempt == entry.attempt {
                Accept::Duplicate
            } else {
                Accept::Stale
            });
        }
        let redelivered = previous.is_some();
        let proof = match &assignment {
            Some(assignment) => ReceiptIdentity::from_assignment(assignment),
            None => ReceiptIdentity::rejected(kind),
        };
        let size_ok = limits::check_deliver_input(cmd).is_ok();
        let reason = if previous.is_some_and(|entry| entry.transmitted) {
            Some("already_transmitted")
        } else if assignment.is_none() || !size_ok {
            Some("unsupported_command")
        } else {
            None
        };
        if let Some(reason) = reason {
            self.reject_named_command(cmd, command_id, reason, proof)
        } else {
            self.append_command(cmd, command_id, redelivered, false, Some(proof))
        }
    }

    fn reject_named_command(
        &mut self,
        cmd: &Command,
        command_id: String,
        reason: &'static str,
        identity: ReceiptIdentity,
    ) -> Result<Accept, StoreError> {
        let inbox_seq = self
            .index
            .get(&command_id)
            .and_then(|entry| entry.inbox_seq);
        let transmitted = self
            .index
            .get(&command_id)
            .is_some_and(|entry| entry.transmitted);
        let execution_id = match &identity {
            ReceiptIdentity::Named(assignment) => Some(assignment.execution_id.clone()),
            _ => None,
        };
        self.append_receipt(ReceiptEntry {
            command_id: command_id.clone(),
            attempt: cmd.dispatch_attempt,
            class: ReceiptClass::Rejected,
            inbox_seq,
            terminal: true,
            transmitted,
            pilot_v1: false,
            execution_id,
            forgotten: false,
            identity: Some(identity),
            pending_rejection: true,
            rejection_reason: Some(reason.to_owned()),
            post_store_rejection: None,
            native_handoff: false,
            native_input_control: NativeInputControlOutcome::default(),
            native_start_unissued: false,
            pending_post_store_rejection: false,
        })?;
        let cj_seq = self.cj.append(
            &RecordBody {
                body: Some(record_body::Body::CommandRejected(CommandRejected {
                    command_id: command_id.clone(),
                    dispatch_attempt: cmd.dispatch_attempt,
                    reason: reason.into(),
                })),
            }
            .encode_to_vec(),
        )?;
        self.append_boundary(AppendBoundary::Cj)?;
        let Some(mut entry) = self.index.get(&command_id).cloned() else {
            return Err(StoreError::ReaderFloor("named rejection proof disappeared"));
        };
        entry.pending_rejection = false;
        if !entry
            .identity
            .as_ref()
            .is_some_and(ReceiptIdentity::is_native)
        {
            entry.rejection_reason = None;
        }
        self.append_receipt(entry)?;
        Ok(Accept::Rejected { cj_seq, reason })
    }

    fn reject_command(
        &mut self,
        cmd: &Command,
        command_id: String,
        reason: &'static str,
    ) -> Result<Accept, StoreError> {
        let cj_seq = self.cj.append(
            &RecordBody {
                body: Some(record_body::Body::CommandRejected(CommandRejected {
                    command_id: cmd.command_id.clone(),
                    dispatch_attempt: cmd.dispatch_attempt,
                    reason: reason.into(),
                })),
            }
            .encode_to_vec(),
        )?;
        self.append_boundary(AppendBoundary::Cj)?;
        let transmitted = self
            .index
            .get(&command_id)
            .is_some_and(|entry| entry.transmitted);
        let inbox_seq = self
            .index
            .get(&command_id)
            .and_then(|entry| entry.inbox_seq);
        let execution_id = match &cmd.kind {
            Some(
                command::Kind::GoStart(_)
                | command::Kind::GoInput(_)
                | command::Kind::GoSteer(_)
                | command::Kind::GoNativeStart(_)
                | command::Kind::GoNativeInput(_)
                | command::Kind::GoNativeSteer(_)
                | command::Kind::GoNativeCompact(_)
                | command::Kind::GuardedStart(_)
                | command::Kind::GuardedInput(_),
            ) => canonical_non_nil_uuid(&cmd.execution_id).then(|| cmd.execution_id.clone()),
            _ => normalized_execution_id(&cmd.execution_id),
        };
        self.append_receipt(ReceiptEntry {
            command_id,
            attempt: cmd.dispatch_attempt,
            class: ReceiptClass::Rejected,
            inbox_seq,
            terminal: true,
            transmitted,
            pilot_v1: false,
            execution_id,
            forgotten: false,
            identity: None,
            pending_rejection: false,
            rejection_reason: None,
            post_store_rejection: None,
            native_handoff: false,
            native_input_control: NativeInputControlOutcome::default(),
            native_start_unissued: false,
            pending_post_store_rejection: false,
        })?;
        Ok(Accept::Rejected { cj_seq, reason })
    }

    fn append_stored_fact(&mut self, cmd: &Command) -> Result<u64, StoreError> {
        let seq = self.cj.append(
            &RecordBody {
                body: Some(record_body::Body::CommandStored(CommandStored {
                    machine_time_ms: machine_time_ms(),
                    command_id: cmd.command_id.clone(),
                    dispatch_attempt: cmd.dispatch_attempt,
                })),
            }
            .encode_to_vec(),
        )?;
        self.append_boundary(AppendBoundary::Cj)?;
        Ok(seq)
    }

    fn append_command(
        &mut self,
        cmd: &Command,
        command_id: String,
        redelivered: bool,
        pilot_v1: bool,
        identity: Option<ReceiptIdentity>,
    ) -> Result<Accept, StoreError> {
        let marker = self.pilot_marker(&command_id, cmd.dispatch_attempt);
        if pilot_v1 {
            write_private_atomic(&marker, b"")?;
        }
        let inbox_seq = self.inbox.append(&cmd.encode_to_vec())?;
        self.append_boundary(AppendBoundary::Inbox)?;
        let cj_seq = self.append_stored_fact(cmd)?;
        self.append_receipt(ReceiptEntry {
            command_id,
            attempt: cmd.dispatch_attempt,
            class: ReceiptClass::Stored,
            inbox_seq: Some(inbox_seq),
            terminal: false,
            transmitted: false,
            pilot_v1,
            execution_id: normalized_execution_id(&cmd.execution_id),
            forgotten: false,
            identity,
            pending_rejection: false,
            rejection_reason: None,
            post_store_rejection: None,
            native_handoff: false,
            native_input_control: NativeInputControlOutcome::default(),
            native_start_unissued: false,
            pending_post_store_rejection: false,
        })?;
        if pilot_v1 {
            fs::remove_file(marker)?;
        }
        Ok(if redelivered {
            Accept::Redelivered { cj_seq }
        } else {
            Accept::Stored { cj_seq }
        })
    }

    fn pilot_marker(&self, command_id: &str, attempt: u32) -> PathBuf {
        self.data_dir
            .join(format!(".pilot-{command_id}-{attempt}.mark"))
    }

    pub fn command_state(&self, command_id: &str) -> Result<Option<CommandState>, StoreError> {
        self.ensure_open()?;
        Ok(self
            .index
            .get(&receipt_id(command_id))
            .map(|entry| CommandState {
                attempt: entry.attempt,
                class: entry.class,
                inbox_seq: entry.inbox_seq,
                terminal: entry.terminal,
                transmitted: entry.transmitted,
                pilot_v1: entry.pilot_v1,
            }))
    }

    pub(crate) fn native_pending_inbox_seq(&self, command_id: &str, attempt: u32) -> Option<u64> {
        let entry = self.index.get(command_id)?;
        if entry.attempt != attempt
            || entry.class != ReceiptClass::Stored
            || entry.terminal
            || entry.transmitted
            || entry.native_input_control.prevented
            || entry.native_input_control.input_rejected
            || !matches!(entry.identity, Some(ReceiptIdentity::Native(_)))
        {
            return None;
        }
        entry.inbox_seq
    }

    pub(crate) fn native_dispatch_allowed(
        &self,
        command: &Command,
        authorization: NativeGoAdmissionAuthorized,
    ) -> Result<bool, StoreError> {
        self.ensure_open()?;
        let _lock = self.lock_data_dir()?;
        self.native_dispatch_allowed_locked(command, authorization)
    }

    fn native_dispatch_allowed_locked(
        &self,
        command: &Command,
        authorization: NativeGoAdmissionAuthorized,
    ) -> Result<bool, StoreError> {
        match self.check_native_admission(authorization) {
            Err(StoreError::ReaderFloorBlocked) => return Ok(false),
            other => other?,
        }
        self.check_native_cj_writable()?;
        Ok(self
            .native_pending_inbox_seq(&command.command_id, command.dispatch_attempt)
            .is_some()
            && self
                .inbox_command(&command.command_id, command.dispatch_attempt)?
                .as_ref()
                == Some(command))
    }

    pub(crate) fn reserve_native_start_preparation(
        &mut self,
        command: &Command,
        authorization: NativeGoAdmissionAuthorized,
    ) -> Result<bool, StoreError> {
        if !matches!(command.kind, Some(command::Kind::GoNativeStart(_))) {
            return Ok(false);
        }
        Ok(self
            .reserve_native_handoff_inner(command, authorization, true)?
            .is_some())
    }

    pub(crate) fn reserve_native_handoff(
        &mut self,
        command: &Command,
        authorization: NativeGoAdmissionAuthorized,
    ) -> Result<Option<NativeHandoffReservation>, StoreError> {
        if matches!(command.kind, Some(command::Kind::GoNativeStart(_)))
            && !self.owns_reserved_native_start(command)
        {
            return Ok(None);
        }
        self.reserve_native_handoff_inner(command, authorization, false)
    }

    fn pending_native_input_controls(&self, command: &Command) -> Result<Vec<Command>, StoreError> {
        Ok(self
            .stored_commands()?
            .into_iter()
            .filter(|pending| {
                pending.execution_id == command.execution_id
                    && pending.execution_generation == command.execution_generation
                    && (matches!(pending.kind, Some(command::Kind::StopExecution(_)))
                        || input_control_target(pending).is_some_and(|(target, attempt, _)| {
                            target == command.command_id && attempt == command.dispatch_attempt
                        }))
            })
            .collect())
    }

    fn reserve_native_handoff_inner(
        &mut self,
        command: &Command,
        authorization: NativeGoAdmissionAuthorized,
        preparing_start: bool,
    ) -> Result<Option<NativeHandoffReservation>, StoreError> {
        self.ensure_open()?;
        let _lock = self.lock_data_dir()?;
        if !self.native_dispatch_allowed_locked(command, authorization)? {
            return Ok(None);
        }
        let mut entry = self
            .index
            .get(&command.command_id)
            .expect("checked receipt")
            .clone();
        // Порядок задаётся приёмом в inbox, даже если актор ещё не обработал управление.
        if matches!(command.kind, Some(command::Kind::GoNativeInput(_))) {
            let controls = self.pending_native_input_controls(command)?;
            if !controls.is_empty() {
                return Ok(Some(NativeHandoffReservation::PendingInputControls(
                    controls,
                )));
            }
        }
        if entry.native_handoff && !entry.native_start_unissued {
            return Ok((!preparing_start).then_some(NativeHandoffReservation::Existing));
        }
        if entry.native_start_unissued && preparing_start {
            return Ok(Some(NativeHandoffReservation::Existing));
        }
        let first_start_write = entry.native_start_unissued && !preparing_start;
        entry.native_handoff = true;
        entry.native_start_unissued = preparing_start;
        self.write_native_handoff(entry)?;
        Ok(Some(if first_start_write {
            NativeHandoffReservation::FirstStart(UnwrittenNativeStart {
                command: Box::new(command.clone()),
                authorization,
            })
        } else {
            NativeHandoffReservation::New
        }))
    }

    pub(crate) fn restore_unwritten_native_start(
        &mut self,
        proof: UnwrittenNativeStart,
    ) -> Result<bool, StoreError> {
        self.ensure_open()?;
        let _lock = self.lock_data_dir()?;
        if !self.native_dispatch_allowed_locked(&proof.command, proof.authorization)?
            || !self.owns_reserved_native_start(&proof.command)
        {
            return Ok(false);
        }
        let mut entry = self
            .index
            .get(&proof.command.command_id)
            .expect("checked receipt")
            .clone();
        if !entry.native_handoff || entry.native_start_unissued {
            return Ok(false);
        }
        entry.native_start_unissued = true;
        self.write_native_handoff(entry)?;
        Ok(true)
    }

    fn write_native_handoff(&mut self, entry: ReceiptEntry) -> Result<(), StoreError> {
        self.append_receipt(entry).inspect_err(|_| {
            self.poisoned = true;
        })
    }

    pub(crate) fn native_start_preparation_only(&self, command: &Command) -> bool {
        self.index.get(&command.command_id).is_some_and(|entry| {
            entry.native_start_unissued && entry.attempt == command.dispatch_attempt
        })
    }

    pub(crate) fn native_start_without_ownership(&self, command: &Command) -> bool {
        self.native_start_preparation_only(command)
            && Uuid::parse_str(&command.execution_id)
                .ok()
                .is_some_and(|id| self.ownership.get(id).is_none())
    }

    pub(crate) fn native_input_receipt(&self, command_id: &str) -> Option<NativeInputReceipt<'_>> {
        let entry = self.index.get(&receipt_id(command_id))?;
        let Some(ReceiptIdentity::Native(assignment)) = &entry.identity else {
            return None;
        };
        (assignment.kind == NativeCommandKind::Input).then_some(NativeInputReceipt {
            execution_id: &assignment.execution_id,
            generation: assignment.execution_generation.parse().ok()?,
            attempt: entry.attempt,
            handoff: entry.native_handoff,
            outcome: entry.native_input_control,
        })
    }

    pub(crate) fn native_input_receipt_matches(
        &self,
        id: &str,
        attempt: u32,
        execution: &str,
        generation: u64,
    ) -> bool {
        self.native_input_receipt(id).is_none_or(|receipt| {
            receipt.attempt == attempt
                && receipt.execution_id == execution
                && receipt.generation == generation
        })
    }

    pub(crate) fn remember_native_input_handoff(
        &mut self,
        command_id: &str,
    ) -> Result<(), StoreError> {
        // Вызывающий сверил попытку и поколение до переноса доказательства из Attached.
        let mut entry = self.index[&receipt_id(command_id)].clone();
        if !entry.native_handoff {
            entry.native_handoff = true;
            self.write_native_handoff(entry)?;
        }
        Ok(())
    }

    pub(crate) fn settle_native_input_controls(
        &mut self,
        execution: &str,
        generation: u64,
        facts: Vec<record_body::Body>,
    ) -> Result<(), StoreError> {
        let mut targets = HashSet::new();
        for fact in facts {
            use record_body::Body;
            let (target, attempt, outcome) = match fact {
                Body::InputRejected(fact) => (
                    fact.command_id,
                    fact.dispatch_attempt,
                    NativeInputOutcome::Rejected,
                ),
                other => {
                    let Some((id, attempt, kind, won)) = input_control_fact(other) else {
                        continue;
                    };
                    (id, attempt, NativeInputOutcome::Control { kind, won })
                }
            };
            if !self.native_input_receipt(&target).is_some_and(|receipt| {
                receipt.execution_id == execution
                    && receipt.generation == generation
                    && receipt.attempt == attempt
            }) {
                continue;
            }
            let key = receipt_id(&target);
            let mut entry = self.index[&key].clone();
            let previous = entry.native_input_control;
            match outcome {
                NativeInputOutcome::Rejected => entry.native_input_control.input_rejected = true,
                NativeInputOutcome::Control { won: true, .. } => {
                    entry.native_input_control.prevented = true
                }
                NativeInputOutcome::Control {
                    kind: InputControl::Cancel,
                    won: false,
                } => {
                    entry.native_input_control.cancel_lost = true;
                }
                NativeInputOutcome::Control {
                    kind: InputControl::Withdraw,
                    won: false,
                } => {
                    entry.native_input_control.withdraw_refused = true;
                }
            }
            // Факт SJ доказывает вручение даже для восстановленной старой квитанции.
            entry.native_handoff = true;
            if entry.native_input_control != previous {
                self.write_native_handoff(entry)?;
            }
            targets.insert((key, attempt));
        }
        if !targets.is_empty() {
            for command in self.stored_commands()? {
                if command.execution_id == execution
                    && command.execution_generation == generation
                    && input_control_target(&command).is_some_and(|(target, attempt, kind)| {
                        targets.contains(&(receipt_id(target), attempt))
                            && self.native_input_receipt(target).is_some_and(|receipt| {
                                receipt
                                    .control_outcome(kind == InputControl::Cancel)
                                    .is_some()
                            })
                    })
                {
                    self.mark_terminal(&command.command_id, command.dispatch_attempt)?;
                }
            }
        }
        Ok(())
    }

    fn is_native_local_cancel_loss(&self, body: &record_body::Body) -> bool {
        matches!(body, record_body::Body::CancelLost(fact)
            if fact.reason == "too_late"
                && self.native_input_receipt(&fact.command_id)
                    .is_some_and(|receipt| receipt.handoff && receipt.attempt == fact.dispatch_attempt))
    }

    pub(crate) fn native_handoff_reserved(&self, command_id: &str, attempt: u32) -> bool {
        self.index
            .get(command_id)
            .is_some_and(|entry| entry.native_handoff && entry.attempt == attempt)
    }

    pub(crate) fn owns_reserved_native_start(&self, command: &Command) -> bool {
        Uuid::parse_str(&command.execution_id)
            .ok()
            .and_then(|id| self.ownership.get(id))
            .is_some_and(|owner| {
                owner.phase == canterlot_proto::worker::ipc::OwnershipPhase::Attached as i32
                    && self.native_start_matches_owner(command, owner)
            })
    }

    pub(crate) fn native_start_matches_owner(
        &self,
        command: &Command,
        owner: &canterlot_proto::worker::ipc::Ownership,
    ) -> bool {
        self.index.get(&command.command_id).is_some_and(|entry| {
            entry.attempt == command.dispatch_attempt
                && Self::native_start_receipt_matches(entry, owner)
        })
    }

    fn native_start_receipt_matches(
        entry: &ReceiptEntry,
        owner: &canterlot_proto::worker::ipc::Ownership,
    ) -> bool {
        entry.native_handoff
            && matches!(&entry.identity, Some(ReceiptIdentity::Native(assignment))
            if assignment.kind == NativeCommandKind::Start && assignment.matches_ownership(owner))
    }

    /// После подтверждённого запуска или закрытия владелец больше не ждёт ответа на Start.
    pub(crate) fn settle_native_owner_start(
        &mut self,
        execution: Uuid,
        generation: u64,
    ) -> Result<(), StoreError> {
        let Some(owner) = self
            .ownership
            .get(execution)
            .filter(|owner| owner.generation == generation && owner.go_native_binding.is_some())
        else {
            return Ok(());
        };
        let matching: Vec<_> = self
            .index
            .values()
            .filter(|entry| !entry.terminal && Self::native_start_receipt_matches(entry, owner))
            .map(|entry| (entry.command_id.clone(), entry.attempt))
            .collect();
        for (command_id, attempt) in matching {
            self.mark_terminal(&command_id, attempt)?;
        }
        Ok(())
    }

    pub(crate) fn native_start_abort_pending(
        &self,
        owner: &canterlot_proto::worker::ipc::Ownership,
    ) -> bool {
        owner.cli_pid == 0 && owner.go_native_binding.is_some()
            && self.index.values().any(|entry| {
                entry.native_start_unissued && entry.post_store_rejection.is_some()
                    && matches!(&entry.identity, Some(ReceiptIdentity::Native(assignment))
                        if assignment.kind == NativeCommandKind::Start && assignment.matches_ownership(owner))
            })
    }

    pub(crate) fn attachment_delivery_allowed(
        &self,
        command: &Command,
    ) -> Result<bool, StoreError> {
        self.ensure_open()?;
        let Some(entry) = self.index.get(&receipt_id(&command.command_id)) else {
            return Ok(false);
        };
        // Именованный допуск V3 хранится без pilot_v1. У обычных и нативных
        // команд возможность доставки вложений остаётся свойством попытки.
        let allowed = match &entry.identity {
            Some(ReceiptIdentity::Named(_)) => matches!(
                command.kind,
                Some(command::Kind::GoInput(_) | command::Kind::GoSteer(_))
            ),
            _ => entry.pilot_v1,
        };
        Ok(allowed
            && !entry.transmitted
            && self
                .inbox_command(&command.command_id, command.dispatch_attempt)?
                .as_ref()
                == Some(command))
    }

    pub(crate) fn delivery_is_closed(
        &self,
        command_id: &str,
        attempt: u32,
    ) -> Result<bool, StoreError> {
        if self
            .command_state(command_id)?
            .is_some_and(|s| s.attempt > attempt || (s.attempt == attempt && s.terminal))
        {
            return Ok(true);
        }
        if self
            .native_input_receipt(command_id)
            .is_some_and(|receipt| {
                receipt.attempt == attempt
                    && (receipt.outcome.prevented || receipt.outcome.input_rejected)
            })
        {
            return Ok(true);
        }
        let mut from = self.cj.first_seq();
        while from <= self.cj.last_seq() {
            for record in self.cj_records_from(from, MAX_MESSAGE_BYTES)? {
                from = record.seq + 1;
                if record
                    .body
                    .and_then(|b| b.body)
                    .as_ref()
                    .filter(|body| !self.is_native_local_cancel_loss(body))
                    .and_then(delivery_outcome_key)
                    == Some((command_id, attempt))
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Исход управления относится к той же попытке, даже если inbox уже очищен.
    /// Успешная отмена или отзыв исключают дальнейшую доставку этой попытки.
    pub(crate) fn input_control_outcome(
        &self,
        command_id: &str,
        attempt: u32,
        cancel: bool,
    ) -> Result<Option<bool>, StoreError> {
        let requested = if cancel {
            InputControl::Cancel
        } else {
            InputControl::Withdraw
        };
        let mut from = self.cj.first_seq();
        while from <= self.cj.last_seq() {
            for record in self.cj_records_from(from, MAX_MESSAGE_BYTES)? {
                from = record.seq + 1;
                if let Some(body) = record.body.and_then(|body| body.body)
                    && let Some((id, fact_attempt, control, prevents_delivery)) =
                        input_control_fact(body)
                    && id == command_id
                    && fact_attempt == attempt
                    && (control == requested || prevents_delivery)
                {
                    return Ok(Some(prevents_delivery));
                }
            }
        }
        Ok(None)
    }

    pub fn inbox_command(
        &self,
        command_id: &str,
        attempt: u32,
    ) -> Result<Option<Command>, StoreError> {
        self.ensure_open()?;
        let Some(entry) = self.index.get(&receipt_id(command_id)) else {
            return Ok(None);
        };
        let Some(seq) = entry.inbox_seq else {
            return Ok(None);
        };
        if entry.attempt != attempt || entry.terminal || entry.class != ReceiptClass::Stored {
            return Ok(None);
        }
        let record = self.inbox.read_from(seq, 0)?.into_iter().next();
        record
            .map(|record| Command::decode(record.payload.as_slice()).map_err(StoreError::from))
            .transpose()
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Диспетчер читает по одной записи, не задерживая квитанции за всем
    /// диапазоном. Устаревший номер после повтора или сжатия пропускается.
    pub(crate) fn pending_command_at(&self, seq: u64) -> Result<Option<Command>, StoreError> {
        self.ensure_open()?;
        if seq < self.inbox.first_seq() {
            return Ok(None);
        }
        let Some(record) = self.inbox.read_from(seq, 0)?.into_iter().next() else {
            return Ok(None);
        };
        if record.seq != seq {
            return Ok(None);
        }
        let command = Command::decode(record.payload.as_slice())?;
        Ok(self
            .command_state(&command.command_id)?
            .filter(|state| {
                !state.terminal
                    && state.class == ReceiptClass::Stored
                    && state.inbox_seq == Some(seq)
                    && state.attempt == command.dispatch_attempt
            })
            .map(|_| command))
    }

    /// Непогашенные сохранённые команды в порядке inbox.
    pub fn stored_commands(&self) -> Result<Vec<Command>, StoreError> {
        self.ensure_open()?;
        let mut entries: Vec<u64> = self
            .index
            .values()
            .filter(|entry| !entry.terminal && entry.class == ReceiptClass::Stored)
            .filter_map(|entry| entry.inbox_seq)
            .collect();
        entries.sort_unstable();
        let mut commands = Vec::new();
        for seq in entries {
            if let Some(record) = self.inbox.read_from(seq, 0)?.into_iter().next()
                && record.seq == seq
            {
                commands.push(Command::decode(record.payload.as_slice())?);
            }
        }
        Ok(commands)
    }

    /// Факт `transmission_started` из SJ: следующие попытки команды отклоняются.
    pub fn note_transmitted(&mut self, command_id: &str) -> Result<(), StoreError> {
        self.ensure_open()?;
        let result = self.record_transmission(&receipt_id(command_id));
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    pub fn append_cj_fact(&mut self, body: record_body::Body) -> Result<u64, StoreError> {
        self.ensure_open()?;
        let result = (|| {
            if let record_body::Body::CommandRejected(fact) = &body
                && let Some(seq) = self.reject_stored_named_if_applicable(fact)?
            {
                return Ok(seq);
            }
            if let record_body::Body::TransmissionStarted(fact) = &body {
                self.check_native_transmission(
                    &receipt_id(&fact.command_id),
                    fact.dispatch_attempt,
                )?;
            }
            let seq = self.cj.append(
                &RecordBody {
                    body: Some(body.clone()),
                }
                .encode_to_vec(),
            )?;
            self.append_boundary(AppendBoundary::Cj)?;
            if let record_body::Body::ExecutionState(fact) = &body {
                self.remember_cancelled_start(fact)?;
            }
            if let record_body::Body::TransmissionStarted(fact) = body {
                self.record_transmission(&receipt_id(&fact.command_id))?;
            }
            Ok(seq)
        })();
        if let Err(error) = &result
            && !matches!(error, StoreError::Journal(JournalError::Truncated { .. }))
        {
            // Отказ до сверки точки обрезки ожидаем: хранилище цело, и после сверки
            // запись пойдёт. Всё остальное требует переоткрытия.
            self.poisoned = true;
        }
        result
    }

    /// Отказ уже принятой именованной команде до передачи оставляет в CJ и
    /// `CommandStored`, и `CommandRejected`. Квитанция заранее получает ту же
    /// неизменяемую личность и явный маркер отказа, поэтому сверка отличает
    /// законный отказ от противоречивой истории и дочиняет его после обрыва.
    fn reject_stored_named_if_applicable(
        &mut self,
        fact: &CommandRejected,
    ) -> Result<Option<u64>, StoreError> {
        let command_id = receipt_id(&fact.command_id);
        let Some(entry) = self.index.get(&command_id).cloned() else {
            if self.hub.floor == ReaderFloorLevel::V4
                && self
                    .known_identity(&command_id)
                    .is_some_and(ReceiptIdentity::is_blocked)
            {
                return Err(StoreError::ReaderFloor(
                    "rejection contradicts blocked tombstone",
                ));
            }
            return Ok(None);
        };
        let Some(identity) = &entry.identity else {
            return Ok(None);
        };
        let _lock = if identity.is_native() {
            if entry.attempt != fact.dispatch_attempt || !identity.is_assignment() {
                return Err(StoreError::ReaderFloor(
                    "native rejection contradicts receipt",
                ));
            }
            let lock = self.lock_data_dir()?;
            self.check_go_admission_ready(ReaderFloorLevel::V4)?;
            Some(lock)
        } else {
            None
        };
        if !identity.is_assignment()
            || entry.attempt != fact.dispatch_attempt
            || !matches!(entry.class, ReceiptClass::Stored)
        {
            return Ok(None);
        }
        if !identity.valid_rejection_reason(&fact.reason) {
            return Err(StoreError::ReaderFloor("invalid named rejection reason"));
        }
        if let Some(existing) = &entry.post_store_rejection {
            if existing != &fact.reason {
                return Err(StoreError::ReaderFloor(
                    "named post-store rejection reason changed",
                ));
            }
            if !entry.pending_post_store_rejection {
                return Ok(Some(self.cj.last_seq()));
            }
        }
        if entry.transmitted
            || (identity.is_native() && entry.terminal && entry.post_store_rejection.is_none())
        {
            return Err(StoreError::ReaderFloor(
                "named post-store rejection after transmission",
            ));
        }
        let mut pending = entry.clone();
        pending.terminal = true;
        pending.post_store_rejection = Some(fact.reason.clone());
        pending.pending_post_store_rejection = true;
        self.append_receipt(pending)?;
        let seq = self.cj.append(
            &RecordBody {
                body: Some(record_body::Body::CommandRejected(fact.clone())),
            }
            .encode_to_vec(),
        )?;
        self.append_boundary(AppendBoundary::Cj)?;
        let Some(mut settled) = self.index.get(&command_id).cloned() else {
            return Err(StoreError::ReaderFloor(
                "named post-store rejection proof disappeared",
            ));
        };
        settled.pending_post_store_rejection = false;
        self.append_receipt(settled)?;
        Ok(Some(seq))
    }

    fn check_native_transmission(&self, command_id: &str, attempt: u32) -> Result<(), StoreError> {
        if let Some(entry) = self.index.get(command_id)
            && entry
                .identity
                .as_ref()
                .is_some_and(ReceiptIdentity::is_native)
            && (entry.attempt != attempt
                || entry.class != ReceiptClass::Stored
                || entry.post_store_rejection.is_some())
        {
            return Err(StoreError::ReaderFloor(
                "transmission contradicts native receipt",
            ));
        }
        Ok(())
    }

    fn record_transmission(&mut self, command_id: &str) -> Result<(), StoreError> {
        if let Some(entry) = self.index.get(command_id)
            && !entry.transmitted
        {
            self.check_native_transmission(command_id, entry.attempt)?;
            let mut entry = entry.clone();
            entry.transmitted = true;
            self.append_receipt(entry)?;
        }
        Ok(())
    }

    pub fn mark_terminal(&mut self, command_id: &str, attempt: u32) -> Result<(), StoreError> {
        self.ensure_open()?;
        let result = (|| {
            if let Some(entry) = self.index.get(&receipt_id(command_id))
                && entry.attempt == attempt
                && !entry.terminal
            {
                let mut entry = entry.clone();
                entry.terminal = true;
                self.append_receipt(entry)?;
            } else if !self.forgotten.contains_key(&receipt_id(command_id))
                && !self.index.contains_key(&receipt_id(command_id))
                && !self.deferred_native.contains(&receipt_id(command_id))
                && Uuid::parse_str(command_id).is_ok()
            {
                // Отмена может прийти раньше самого ввода; сохраняем её после compaction CJ.
                self.append_receipt(ReceiptEntry {
                    command_id: receipt_id(command_id),
                    attempt,
                    class: ReceiptClass::Stored,
                    inbox_seq: None,
                    terminal: true,
                    transmitted: false,
                    pilot_v1: false,
                    execution_id: None,
                    forgotten: false,
                    identity: None,
                    pending_rejection: false,
                    rejection_reason: None,
                    post_store_rejection: None,
                    native_handoff: false,
                    native_input_control: NativeInputControlOutcome::default(),
                    native_start_unissued: false,
                    pending_post_store_rejection: false,
                })?;
            }
            self.release_inbox()
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    /// Убирает квитанции исполнений забытого разговора: из индекса и с диска, оставляя
    /// надгробия до тех пор, пока `CJ` или inbox ещё помнят команды.
    /// Квитанция самой команды забывания (`keep_command_id`) остаётся, чтобы повтор
    /// команды после потерянного подтверждения оставался дубликатом и не запускал работу
    /// заново. Старые записи без `execution_id` сопоставляются по записи inbox, пока она
    /// жива; без неё квитанция остаётся, как и раньше.
    pub fn forget_receipts(
        &mut self,
        execution_ids: &[String],
        keep_command_id: &str,
    ) -> Result<usize, StoreError> {
        self.ensure_open()?;
        if execution_ids.is_empty() {
            return Ok(0);
        }
        let wanted: HashSet<String> = execution_ids.iter().map(|id| receipt_id(id)).collect();
        let keep = receipt_id(keep_command_id);
        let mut victims = HashSet::new();
        for (command_id, entry) in &self.index {
            if command_id == &keep {
                continue;
            }
            if self
                .receipt_execution_id(entry)?
                .is_some_and(|id| wanted.contains(&id))
            {
                victims.insert(command_id.clone());
            }
        }
        if victims.is_empty() {
            return Ok(0);
        }
        let tombstones: HashMap<String, ReceiptEntry> = victims
            .iter()
            .map(|command_id| {
                let entry = &self.index[command_id];
                (
                    command_id.clone(),
                    Self::forgotten_receipt(command_id, entry.attempt, entry.identity.is_some()),
                )
            })
            .collect();
        let survivors: Vec<ReceiptEntry> = self
            .index
            .iter()
            .filter(|(command_id, _)| !victims.contains(*command_id))
            .map(|(_, entry)| entry.clone())
            .chain(self.forgotten.values().cloned())
            .chain(tombstones.values().cloned())
            .collect();
        let result = (|| {
            self.rewrite_receipts(&survivors)?;
            self.index
                .retain(|command_id, _| !victims.contains(command_id));
            self.forgotten.extend(tombstones);
            self.release_inbox()
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        result.map(|()| victims.len())
    }

    /// Исполнение, записанное в квитанции, или найденное в её записи inbox.
    fn receipt_execution_id(&self, entry: &ReceiptEntry) -> Result<Option<String>, StoreError> {
        if let Some(execution_id) = &entry.execution_id {
            return Ok(Some(execution_id.clone()));
        }
        let Some(seq) = entry.inbox_seq else {
            return Ok(None);
        };
        if seq < self.inbox.first_seq() {
            return Ok(None);
        }
        let Some(record) = self.inbox.read_from(seq, 0)?.into_iter().next() else {
            return Ok(None);
        };
        if record.seq != seq {
            return Ok(None);
        }
        let command = Command::decode(record.payload.as_slice())?;
        if receipt_id(&command.command_id) != entry.command_id
            || command.dispatch_attempt != entry.attempt
        {
            return Ok(None);
        }
        Ok(normalized_execution_id(&command.execution_id))
    }

    /// Переписывает журнал квитанций без удалённых записей: новый журнал во временном
    /// каталоге, fsync, затем обмен каталогов. Сбой на любом шаге оставляет либо старый,
    /// либо новый журнал; незавершённый обмен дочищает [`recover_receipts_rewrite`] при
    /// открытии хранилища.
    fn rewrite_receipts(&mut self, live: &[ReceiptEntry]) -> Result<(), StoreError> {
        // Замена каталога стирает и карантин. Переносим доверие только
        // с целого журнала, пока старый писатель ещё владеет им.
        #[cfg(feature = "test-seams")]
        let lineage = self
            .input_lineage
            .take()
            .filter(|lineage| lineage.receipts_intact(&self.data_dir, &self.receipts));
        let staging = self.data_dir.join(RECEIPTS_REWRITE);
        let previous = self.data_dir.join(RECEIPTS_PREVIOUS);
        remove_dir_if_exists(&staging)?;
        remove_dir_if_exists(&previous)?;
        let mut journal = Journal::create(&staging, self.receipts.id(), JournalOptions::default())?;
        append_receipt_entries(&mut journal, live)?;
        drop(journal);
        #[cfg(test)]
        self.after_rewrite_step(tests::RewritePoint::BeforeRename);
        let receipts = self.data_dir.join("receipts");
        fs::rename(&receipts, &previous)?;
        sync_data_dir(&self.data_dir)?;
        #[cfg(test)]
        self.after_rewrite_step(tests::RewritePoint::AfterOldMoved);
        fs::rename(&staging, &receipts)?;
        sync_data_dir(&self.data_dir)?;
        #[cfg(test)]
        self.after_rewrite_step(tests::RewritePoint::AfterNewMoved);
        let new = open_journal(&receipts)?;
        let old = std::mem::replace(&mut self.receipts, new);
        drop(old);
        #[cfg(feature = "test-seams")]
        {
            self.input_lineage = lineage.and_then(|lineage| lineage.after_rewrite(&receipts));
        }
        remove_dir_if_exists(&previous)?;
        sync_data_dir(&self.data_dir)?;
        Ok(())
    }

    fn release_inbox(&mut self) -> Result<(), StoreError> {
        // Без решения по CJ отсутствие квитанции не доказывает, что inbox
        // можно удалить. После Seal журнал сохраняется для восстановления.
        if self.cj.truncated_from().is_some() || self.cj.is_sealed().is_some() {
            return Ok(());
        }
        let floor = self
            .index
            .values()
            .filter(|entry| !entry.terminal)
            .filter_map(|entry| entry.inbox_seq)
            .min()
            .map_or(self.inbox.last_seq(), |seq| seq - 1);
        self.inbox.ack(floor)?;
        self.append_boundary(AppendBoundary::InboxAck)?;
        self.inbox.compact()?;
        self.append_boundary(AppendBoundary::InboxCompact)?;
        Ok(())
    }

    /// Первое нативное владение должно ссылаться на принятое назначение
    /// запуска. Обычный журнал владения не может создать такую запись.
    #[doc(hidden)]
    pub fn append_native_ownership_authorized(
        &mut self,
        record: canterlot_proto::worker::ipc::Ownership,
        authorization: NativeGoAdmissionAuthorized,
    ) -> Result<(), StoreError> {
        self.ensure_open()?;
        let _lock = self.lock_data_dir()?;
        self.check_native_admission(authorization)?;
        self.check_native_cj_writable()?;
        let Some(binding) = &record.go_native_binding else {
            return Err(StoreError::ReaderFloor(
                "native ownership requires a binding",
            ));
        };
        let id = Uuid::parse_str(&record.execution_id)?;
        check_native_restore_generation(binding, self.hub.restore_generation)?;
        let previously_owned = self
            .ownership
            .get(id)
            .is_some_and(|owner| owner.go_native_binding.is_some());
        if !previously_owned
            && !self.index.values().any(|entry| {
                matches!(
                    &entry.identity,
                    Some(ReceiptIdentity::Native(assignment))
                        if assignment.kind == NativeCommandKind::Start
                        && !entry.terminal
                        && assignment.matches_ownership(&record)
                )
            })
        {
            return Err(StoreError::ReaderFloor(
                "native ownership lacks an admitted start",
            ));
        }
        self.ownership.append_native(record, authorization)
    }

    /// Восстановление меняет только уже доказанное нативное владение.
    pub(crate) fn update_ownership(
        &mut self,
        record: canterlot_proto::worker::ipc::Ownership,
    ) -> Result<(), StoreError> {
        self.ensure_open()?;
        let Some(binding) = &record.go_native_binding else {
            return self.ownership.append(record);
        };
        let _lock = self.lock_data_dir()?;
        self.check_go_admission_ready(ReaderFloorLevel::V4)?;
        self.check_native_cj_writable()?;
        check_native_restore_generation(binding, self.hub.restore_generation)?;
        self.ownership.update_native(record)
    }

    pub fn ownership(&self) -> &OwnershipStore {
        &self.ownership
    }

    pub fn start_cancelled(&self, execution: Uuid) -> bool {
        self.cancelled_starts.executions.contains(&execution)
    }

    pub(crate) fn native_start_cancelled(&self, execution: Uuid, generation: u64) -> bool {
        self.cancelled_starts
            .generations
            .get(&execution)
            .is_some_and(|generations| generations.contains(&generation.to_string()))
    }

    pub(crate) fn cancel_native_start(
        &mut self,
        execution: Uuid,
        generation: u64,
    ) -> Result<Vec<(u64, canterlot_proto::worker::v1::ExecutionState)>, StoreError> {
        use canterlot_proto::worker::v1::ExecutionState;

        let execution_id = execution.to_string();
        let mut states = Vec::new();
        if !self.native_start_cancelled(execution, generation) {
            let state = ExecutionState {
                execution_id: execution_id.clone(),
                generation,
                state: "stopped".into(),
                outcome: "start_cancelled".into(),
                ..Default::default()
            };
            let seq = self.append_cj_fact(record_body::Body::ExecutionState(state.clone()))?;
            states.push((seq, state));
        }
        let (starts, stops): (Vec<_>, Vec<_>) = self
            .stored_commands()?
            .into_iter()
            .filter(|command| {
                command.execution_id == execution_id
                    && command.execution_generation == generation
                    && matches!(
                        command.kind,
                        Some(command::Kind::GoNativeStart(_) | command::Kind::StopExecution(_))
                    )
            })
            .partition(|command| matches!(command.kind, Some(command::Kind::GoNativeStart(_))));
        // Stop может быть погашен после сбоя только если факт уже записан
        // и текущие выдачи Start погашены, включая заменившие выдачу актора.
        for command in starts.into_iter().chain(stops) {
            self.mark_terminal(&command.command_id, command.dispatch_attempt)?;
        }
        Ok(states)
    }

    pub(crate) fn recover_native_start_cancellations(&mut self) -> Result<(), StoreError> {
        let mut released = HashSet::new();
        let mut recover = HashSet::new();
        for owner in self.ownership.released() {
            if owner.go_native_binding.is_some() && owner.released_reason == "start_cancelled" {
                let execution = Uuid::parse_str(&owner.execution_id)?;
                released.insert((execution, owner.generation));
                if !self.native_start_cancelled(execution, owner.generation) {
                    recover.insert((execution, owner.generation));
                }
            }
        }
        // Маркер живёт после подтверждения CJ. Он позволяет погасить текущую
        // выдачу даже если Stop успел погаситься до обрыва.
        for command in self.stored_commands()? {
            let Ok(execution) = Uuid::parse_str(&command.execution_id) else {
                continue;
            };
            let generation = command.execution_generation;
            let key = (execution, generation);
            if (matches!(command.kind, Some(command::Kind::GoNativeStart(_)))
                && self.native_start_cancelled(execution, generation))
                || (matches!(command.kind, Some(command::Kind::StopExecution(_)))
                    && released.contains(&key))
            {
                recover.insert(key);
            }
        }
        for (execution, generation) in recover {
            self.cancel_native_start(execution, generation)?;
        }
        Ok(())
    }

    pub(crate) fn stop_unowned_native_start(
        &mut self,
        execution: Uuid,
        command: &Command,
    ) -> Result<Option<Vec<(u64, canterlot_proto::worker::v1::ExecutionState)>>, StoreError> {
        if self.ownership.get(execution).is_some() {
            return Ok(None);
        }
        let generation = command.execution_generation.to_string();
        let cancelled = self.native_start_cancelled(execution, command.execution_generation);
        let mut has_native_start = false;
        let mut has_matching_start = false;
        for entry in self.index.values() {
            if let Some(ReceiptIdentity::Native(assignment)) = &entry.identity
                && assignment.kind == NativeCommandKind::Start
                && assignment.execution_id == command.execution_id
            {
                if !entry.terminal {
                    has_native_start = true;
                    has_matching_start |= assignment.execution_generation == generation;
                } else if self
                    .cancelled_starts
                    .generations
                    .get(&execution)
                    .is_some_and(|generations| {
                        generations.contains(&assignment.execution_generation)
                    })
                {
                    has_native_start = true;
                }
            }
        }
        if !cancelled && !has_native_start {
            return Ok(None);
        }
        if self
            .inbox_command(&command.command_id, command.dispatch_attempt)?
            .as_ref()
            != Some(command)
        {
            return Ok(Some(Vec::new()));
        }
        if cancelled || has_matching_start {
            return self
                .cancel_native_start(execution, command.execution_generation)
                .map(Some);
        }
        self.mark_terminal(&command.command_id, command.dispatch_attempt)?;
        Ok(Some(Vec::new()))
    }

    pub(crate) fn pending_start_stops(
        &self,
        command: &Command,
    ) -> Result<Vec<Command>, StoreError> {
        Ok(self
            .stored_commands()?
            .into_iter()
            .filter(|pending| {
                pending.execution_id == command.execution_id
                    && pending.execution_generation == command.execution_generation
                    && matches!(pending.kind, Some(command::Kind::StopExecution(_)))
            })
            .collect())
    }

    fn remember_cancelled_start(
        &mut self,
        fact: &canterlot_proto::worker::v1::ExecutionState,
    ) -> Result<(), StoreError> {
        if fact.state == "stopped" && fact.outcome == "start_cancelled" {
            let id = Uuid::parse_str(&fact.execution_id)?;
            self.remember_cancelled_start_uuid(id, fact.generation)?;
        }
        Ok(())
    }

    fn remember_cancelled_start_uuid(
        &mut self,
        id: Uuid,
        generation: u64,
    ) -> Result<(), StoreError> {
        let added = self.cancelled_starts.executions.insert(id);
        let exact = self
            .cancelled_starts
            .generations
            .entry(id)
            .or_default()
            .insert(generation.to_string());
        if added || exact {
            write_private_atomic(
                &self.data_dir.join("cancelled_starts.toml"),
                toml::to_string(&self.cancelled_starts)?.as_bytes(),
            )?;
        }
        Ok(())
    }

    fn retire_owner_lost(&mut self, execution: &str, seq: u64) -> Result<(), StoreError> {
        self.ownership
            .retire_owner_lost(Uuid::parse_str(execution)?, seq)
    }

    pub fn ownership_mut(&mut self) -> Result<&mut OwnershipStore, StoreError> {
        self.ensure_open()?;
        Ok(&mut self.ownership)
    }

    fn append_boundary(&self, point: AppendBoundary) -> Result<(), StoreError> {
        #[cfg(test)]
        {
            let test_point = match point {
                AppendBoundary::Inbox => tests::AppendPoint::Inbox,
                AppendBoundary::Cj => tests::AppendPoint::Cj,
                AppendBoundary::Receipt => tests::AppendPoint::Receipt,
                AppendBoundary::InboxAck => tests::AppendPoint::InboxAck,
                AppendBoundary::InboxCompact => tests::AppendPoint::InboxCompact,
            };
            self.after_append(test_point);
            if self.fail_after == Some(test_point) {
                let error = if self.fail_disk_full {
                    io::Error::from_raw_os_error(rustix::io::Errno::NOSPC.raw_os_error())
                } else {
                    io::Error::other("injected write failure")
                };
                return Err(error.into());
            }
        }
        #[cfg(feature = "fault-injection")]
        if let Some(probe) = &self.probe {
            use crate::fault_injection::StoreAppendPoint;
            probe.appended(match point {
                AppendBoundary::Inbox => StoreAppendPoint::Inbox,
                AppendBoundary::Cj => StoreAppendPoint::Cj,
                AppendBoundary::Receipt => StoreAppendPoint::Receipt,
                AppendBoundary::InboxAck => StoreAppendPoint::InboxAck,
                AppendBoundary::InboxCompact => StoreAppendPoint::InboxCompact,
            });
        }
        let _ = point;
        Ok(())
    }

    pub fn peek_next_unacknowledged(
        &self,
        journal_id: Uuid,
    ) -> Result<Option<RecordBody>, StoreError> {
        self.ensure_open()?;
        if journal_id == self.cj_journal_id()? {
            return Ok(self
                .cj_records_from(self.cj.acked_seq().saturating_add(1), 0)?
                .into_iter()
                .next()
                .and_then(|r| r.body));
        }
        let record = self
            .ownership
            .live()
            .into_iter()
            .find(|r| r.sj_journal_id == journal_id.to_string());
        let Some(record) = record else {
            return Ok(None);
        };
        peek_sj_head(&PathBuf::from(&record.exec_dir).join("sj"), journal_id)
    }

    pub fn journal_next_requires_pilot(&self, journal_id: Uuid) -> Result<bool, StoreError> {
        Ok(self
            .peek_next_unacknowledged(journal_id)?
            .as_ref()
            .is_some_and(requires_pilot))
    }

    /// Последний номер журнала управления, без проверки открытости: только для сравнения.
    pub fn cj_last_seq(&self) -> u64 {
        self.cj.last_seq()
    }

    pub fn cj_cursor(&self) -> Result<JournalCursor, StoreError> {
        self.ensure_open()?;
        Ok(JournalCursor {
            journal_id: self.cj_journal_id()?.to_string(),
            first_stored_seq: self.cj.first_seq(),
            last_seq: self.cj.last_seq(),
            acked_seq_known_to_worker: self.cj.acked_seq(),
        })
    }

    /// Точка обрезки `CJ`, ещё не сверенная с курсором хаба. Пока она есть, журнал
    /// не пишет: новый номер мог бы лечь в уже закоммиченный хабом диапазон. Значение
    /// берётся из открытого журнала: он уже ограничил точку концом файла, а повторное
    /// чтение маркера вернуло бы неограниченную.
    pub fn cj_pending_truncation(&self) -> Result<Option<PendingTruncation>, StoreError> {
        self.ensure_open()?;
        Ok(self
            .cj
            .truncated_from()
            .map(|last_intact_seq| PendingTruncation {
                journal_id: self.cj.id(),
                first_stored_seq: self.cj.first_seq(),
                last_intact_seq,
                acked_seq: self.cj.acked_seq(),
            }))
    }

    /// Конец `CJ` при открытии, до восстановления: целый хвост, потерянный без маркера,
    /// виден только в сравнении с курсором хаба.
    pub fn cj_open_last_seq(&self) -> u64 {
        self.cj_open_last_seq
    }

    /// Решение сверки точки обрезки `CJ`: продолжить нумерацию или запечатать журнал.
    /// Точка обрезки нужна и чистому журналу: маркера у него нет, а хаб мог уйти выше
    /// его конца. После продолжения восстановление, отложенное открытием, повторяется.
    pub fn resolve_cj_truncation(
        &mut self,
        decision: TruncationDecision,
        last_intact_seq: u64,
    ) -> Result<(), StoreError> {
        self.ensure_open()?;
        match decision {
            TruncationDecision::Resume if self.cj.is_sealed().is_some() => {
                return Err(StoreError::CjSealed);
            }
            TruncationDecision::Resume => {
                if let Err(error) = self.reconcile(true) {
                    self.poisoned = true;
                    return Err(error);
                }
            }
            TruncationDecision::Seal if self.cj.truncated_from().is_some() => {
                self.cj.resolve_truncation(decision)?;
            }
            TruncationDecision::Seal => self.cj.seal_above(last_intact_seq)?,
        }
        Ok(())
    }

    pub fn cj_records_from(
        &self,
        from_seq: u64,
        max_bytes: usize,
    ) -> Result<Vec<JournalRecord>, StoreError> {
        self.ensure_open()?;
        self.cj
            .read_from(from_seq, max_bytes)?
            .into_iter()
            .map(|record| {
                Ok(JournalRecord {
                    seq: record.seq,
                    body: Some(RecordBody::decode(record.payload.as_slice())?),
                })
            })
            .collect()
    }

    pub fn on_cj_ack(&mut self, up_to: u64) -> Result<(), StoreError> {
        self.ensure_open()?;
        // Подтверждение за концом журнала — ошибка протокола, а не порча диска:
        // журнал не трогаем и не закрываем хранилище.
        if up_to > self.cj.last_seq() {
            return Err(StoreError::CjAckBeyondEnd);
        }
        let result = (|| {
            self.cj.ack(up_to)?;
            let up_to = self.cj.acked_seq();
            let mut controls = HashMap::new();
            let mut next = self.cj.first_seq();
            while next <= up_to {
                let records = self.cj_records_from(next, MAX_MESSAGE_BYTES)?;
                if records.is_empty() {
                    break;
                }
                for record in records {
                    next = record.seq + 1;
                    if record.seq > up_to {
                        break;
                    }
                    let Some(body) = record.body.and_then(|body| body.body) else {
                        continue;
                    };
                    if let record_body::Body::ExecutionState(fact) = &body
                        && fact.state == "owner_lost"
                    {
                        self.retire_owner_lost(&fact.execution_id, record.seq)?;
                    }
                    if let Some((target, attempt, control, prevents_delivery)) =
                        input_control_fact(body)
                    {
                        controls
                            .entry((receipt_id(&target), attempt, control))
                            .or_insert(prevents_delivery);
                    }
                }
            }
            // После обрыва исход мог остаться без квитанции запроса. Она должна
            // пережить удаление сегмента, даже если его актор ещё не восстановлен.
            if !controls.is_empty() {
                for request in self.stored_commands()? {
                    let (target, attempt, kind) = match request.kind {
                        Some(command::Kind::CancelInput(control)) => (
                            control.target_command_id,
                            control.target_dispatch_attempt,
                            InputControl::Cancel,
                        ),
                        Some(command::Kind::WithdrawInput(control)) => (
                            control.target_command_id,
                            control.target_dispatch_attempt,
                            InputControl::Withdraw,
                        ),
                        _ => continue,
                    };
                    let key = (receipt_id(&target), attempt, kind);
                    if let Some(&prevents_delivery) = controls.get(&key)
                        && self.native_input_receipt_matches(
                            &target,
                            attempt,
                            &request.execution_id,
                            request.execution_generation,
                        )
                        && self
                            .index
                            .get(&key.0)
                            .and_then(|entry| entry.execution_id.as_deref())
                            .is_none_or(|execution| execution == request.execution_id)
                    {
                        if prevents_delivery {
                            self.mark_terminal(&target, attempt)?;
                        }
                        self.mark_terminal(&request.command_id, request.dispatch_attempt)?;
                    }
                }
            }
            self.cj.compact()?;
            Ok(())
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        #[cfg(feature = "fault-injection")]
        if result.is_ok() {
            self.record_snapshot()?;
        }
        result
    }

    pub fn restore_generation(&self) -> Result<Option<Uuid>, StoreError> {
        self.ensure_open()?;
        Ok(self.hub.restore_generation)
    }

    pub fn set_restore_generation(&mut self, g: Uuid) -> Result<(), StoreError> {
        self.ensure_open()?;
        let result = self.write_restore_generation(g);
        if let Err(error) = &result
            && !matches!(error, StoreError::NativeRestoreGenerationMismatch)
        {
            self.poisoned = true;
        }
        result
    }

    fn lock_data_dir(&self) -> Result<File, StoreError> {
        let dir = File::open(&self.data_dir)?;
        run_before_reader_floor_lock_hook();
        rustix::fs::flock(&dir, rustix::fs::FlockOperation::LockExclusive)
            .map_err(io::Error::from)?;
        Ok(dir)
    }

    fn check_disk_transition(&self, disk: &HubState) -> Result<(), StoreError> {
        if disk.restore_generation != self.hub.restore_generation {
            return Err(StoreError::ReaderFloor(
                "restore generation changed on disk",
            ));
        }
        if disk.floor < self.hub.floor {
            return Err(StoreError::ReaderFloor(
                if disk.floor == ReaderFloorLevel::Legacy {
                    "reader floor metadata disappeared"
                } else {
                    "reader floor metadata regressed on disk"
                },
            ));
        }
        Ok(())
    }

    fn check_native_generation_change(&self, generation: Uuid) -> Result<(), StoreError> {
        for entry in self.index.values() {
            if let Some(ReceiptIdentity::Native(assignment)) = &entry.identity {
                assignment.check_restore_generation(Some(generation))?;
            }
        }
        for owner in self.ownership.native_records() {
            if let Some(binding) = &owner.go_native_binding {
                check_native_restore_generation(binding, Some(generation))?;
            }
        }
        // Квитанции может ещё не быть у команды, удерживаемой до сверки CJ.
        let mut from_seq = self.inbox.first_seq();
        while from_seq <= self.inbox.last_seq() {
            for record in self.inbox.read_from(from_seq, MAX_MESSAGE_BYTES)? {
                from_seq = record.seq + 1;
                let cmd = Command::decode(record.payload.as_slice())?;
                if let Some(kind) = NativeCommandKind::from_command(&cmd) {
                    let assignment = NativeAssignment::from_command(&cmd, kind)
                        .ok_or(StoreError::ReaderFloor("invalid native command evidence"))?;
                    assignment.check_restore_generation(Some(generation))?;
                }
            }
        }
        Ok(())
    }

    fn write_restore_generation(&mut self, g: Uuid) -> Result<(), StoreError> {
        let _lock = self.lock_data_dir()?;
        let disk = load_hub_state(&self.data_dir)?;
        self.check_disk_transition(&disk.hub)?;
        let effective = disk.hub.floor.max(self.hub.floor);
        if effective == ReaderFloorLevel::V4 && Some(g) != self.hub.restore_generation {
            self.check_native_generation_change(g)?;
        }
        if effective == ReaderFloorLevel::Legacy {
            let hub = PlainHubState {
                restore_generation: Some(g),
            };
            let bytes = toml::to_string(&hub)?;
            self.write_atomic_metadata(
                "hub",
                &self.data_dir.join("hub.toml"),
                bytes.as_bytes(),
                false,
            )?;
            self.hub = HubState {
                restore_generation: Some(g),
                floor: ReaderFloorLevel::Legacy,
                floor_witness_synced: None,
            };
            return Ok(());
        }
        self.write_versioned_hub(g, effective)?;
        let witness = if effective == ReaderFloorLevel::V4 {
            // Смена поколения сохраняет уже записанный основной барьер, но
            // не завершает прерванное нативное включение.
            disk.witness
        } else {
            if disk.witness != Some(effective) {
                self.write_reader_floor_witness(effective)?;
            }
            Some(effective)
        };
        self.hub = HubState {
            restore_generation: Some(g),
            floor: effective,
            floor_witness_synced: witness,
        };
        Ok(())
    }

    /// Локальное первое включение именованного Go: единственная точка перехода
    /// на барьер чтения третьей версии. Вызывается под закрытым выпуском выдачи
    /// (никакой новый супервизор не стартует между проверкой и записью), сохраняет
    /// UUID восстановления, уважает маркер отката и не трогает чужую работу.
    #[doc(hidden)]
    pub fn activate_named_go_local_opt_in(
        &mut self,
        authorization: NamedGoLocalOptInAuthorized,
    ) -> Result<NamedGoLocalOptIn, StoreError> {
        authorization.consume();
        self.ensure_open()?;
        let result = self.activate_named_go_local_opt_in_inner();
        if let Err(error) = &result
            && !matches!(error, StoreError::ReaderFloorBlocked)
        {
            self.poisoned = true;
        }
        result
    }

    fn activate_named_go_local_opt_in_inner(&mut self) -> Result<NamedGoLocalOptIn, StoreError> {
        let outcome = self.activate_go_reader_floor(ReaderFloorLevel::V3)?;
        Ok(match outcome {
            NamedGoLocalOptInOutcome::Activated => NamedGoLocalOptIn {
                outcome,
                admission: Some(NamedGoAdmissionAuthorized { _private: () }),
            },
            NamedGoLocalOptInOutcome::Deferred(deferral) => NamedGoLocalOptIn::deferred(deferral),
        })
    }

    #[doc(hidden)]
    pub fn activate_native_go_local_opt_in(
        &mut self,
        _authorization: NativeGoLocalOptInAuthorized,
    ) -> Result<NativeGoLocalOptIn, StoreError> {
        self.ensure_open()?;
        let result = self.activate_go_reader_floor(ReaderFloorLevel::V4);
        if result.is_err() {
            self.poisoned = true;
        }
        let outcome = result?;
        Ok(NativeGoLocalOptIn {
            outcome,
            admission: match outcome {
                NamedGoLocalOptInOutcome::Activated => Some(NativeGoAdmissionAuthorized {
                    #[cfg(feature = "test-seams")]
                    opening: self.opening,
                    journal: self.cj.id(),
                    restore_generation: self
                        .hub
                        .restore_generation
                        .expect("floor requires generation"),
                }),
                NamedGoLocalOptInOutcome::Deferred(_) => None,
            },
        })
    }

    fn activate_go_reader_floor(
        &mut self,
        target: ReaderFloorLevel,
    ) -> Result<NamedGoLocalOptInOutcome, StoreError> {
        let _lock = self.lock_data_dir()?;
        match fs::symlink_metadata(self.data_dir.join(READER_ROLLBACK_INTENT)) {
            Ok(_) => {
                return Ok(NamedGoLocalOptInOutcome::Deferred(
                    NamedGoLocalOptInDeferral::RollbackIntent,
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let disk = load_hub_state(&self.data_dir)?;
        self.check_disk_transition(&disk.hub)?;
        let effective = disk.hub.floor.max(self.hub.floor);
        let completing_native =
            target == ReaderFloorLevel::V4 && disk.witness != Some(ReaderFloorLevel::V4);
        if (effective < target || completing_native)
            && let Some(deferral) = self.named_go_activation_blocker()?
        {
            return Ok(NamedGoLocalOptInOutcome::Deferred(deferral));
        }
        let Some(generation) = self.hub.restore_generation else {
            return Err(StoreError::ReaderFloor(
                "restore generation is not established",
            ));
        };
        let floor = effective.max(target);
        // Старый читатель обязан увидеть основной барьер даже после обрыва до
        // второго свидетельства. Нативный допуск появляется только после обоих.
        if effective < floor {
            self.write_versioned_hub(generation, floor)?;
        }
        let witness = target.max(disk.witness.unwrap_or_default());
        if disk.witness != Some(witness) {
            self.write_reader_floor_witness(witness)?;
        } else {
            self.confirm_reader_floor_witness(Some(witness))?;
        }
        self.hub = HubState {
            restore_generation: Some(generation),
            floor,
            floor_witness_synced: Some(witness),
        };
        Ok(NamedGoLocalOptInOutcome::Activated)
    }

    /// Живая или неоднозначная работа, которая не даёт поднять общий барьер
    /// чтения: незавершённые владения и их процессы, живые журналы SJ и
    /// несверенные хвосты локальных журналов. Ничего не пишет, не создаёт
    /// файлов замков и не переходит по ссылкам.
    fn named_go_activation_blocker(&self) -> Result<Option<NamedGoLocalOptInDeferral>, StoreError> {
        if self.cj.truncated_from().is_some()
            || self.cj.is_sealed().is_some()
            || self.inbox.truncated_from().is_some()
            || self.inbox.is_sealed().is_some()
            || self.receipts.truncated_from().is_some()
            || self.receipts.is_sealed().is_some()
            || self.index.values().any(|entry| {
                !entry.terminal || entry.pending_rejection || entry.pending_post_store_rejection
            })
        {
            return Ok(Some(NamedGoLocalOptInDeferral::UnfinishedJournal));
        }
        let mut unreleased = self.ownership.unreleased();
        unreleased.sort_by_key(|record| record.execution_id.clone());
        if let Some(record) = unreleased.first() {
            return Ok(Some(match OwnershipPhase::try_from(record.phase) {
                Ok(OwnershipPhase::Spawning | OwnershipPhase::Attached) => {
                    NamedGoLocalOptInDeferral::ActiveOwnership
                }
                _ => NamedGoLocalOptInDeferral::AmbiguousOwnership,
            }));
        }
        let mut released = self.ownership.released();
        released.sort_by_key(|record| record.execution_id.clone());
        for record in released {
            for (pid, ticks) in [
                (record.supervisor_pid, record.supervisor_start_ticks),
                (record.cli_pid, record.cli_start_ticks),
            ] {
                match process_identity_state(pid, ticks) {
                    ProcessIdentityState::Dead => {}
                    ProcessIdentityState::Alive => {
                        return Ok(Some(NamedGoLocalOptInDeferral::ActiveOwnership));
                    }
                    ProcessIdentityState::Ambiguous => {
                        return Ok(Some(NamedGoLocalOptInDeferral::AmbiguousOwnership));
                    }
                }
            }
        }
        let executions = self.data_dir.join("executions");
        let metadata = match fs::symlink_metadata(&executions) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Ok(Some(NamedGoLocalOptInDeferral::AmbiguousOwnership)),
        };
        if !metadata.file_type().is_dir() {
            return Ok(Some(NamedGoLocalOptInDeferral::AmbiguousOwnership));
        }
        let entries = match fs::read_dir(&executions) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Ok(Some(NamedGoLocalOptInDeferral::AmbiguousOwnership)),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => return Ok(Some(NamedGoLocalOptInDeferral::AmbiguousOwnership)),
            };
            let path = entry.path();
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Ok(Some(NamedGoLocalOptInDeferral::AmbiguousOwnership)),
            };
            if !metadata.file_type().is_dir() {
                return Ok(Some(NamedGoLocalOptInDeferral::AmbiguousOwnership));
            }
            let sj = path.join("sj");
            match fs::symlink_metadata(&sj) {
                Ok(metadata) if metadata.file_type().is_dir() => {}
                Ok(_) => return Ok(Some(NamedGoLocalOptInDeferral::AmbiguousOwnership)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Ok(Some(NamedGoLocalOptInDeferral::AmbiguousOwnership)),
            }
            match probe_sj_journal(&sj) {
                SjJournalProbe::Drained => {}
                SjJournalProbe::Locked => {
                    return Ok(Some(NamedGoLocalOptInDeferral::ActiveOwnership));
                }
                SjJournalProbe::Unfinished => {
                    return Ok(Some(NamedGoLocalOptInDeferral::UnfinishedJournal));
                }
                SjJournalProbe::Ambiguous => {
                    return Ok(Some(NamedGoLocalOptInDeferral::AmbiguousOwnership));
                }
            }
        }
        Ok(None)
    }

    /// Единая точка первого долговечного перехода: вызывается перед новым
    /// необратимым действием, но не при обычном запуске и не для старых команд.
    pub fn ensure_bound_reader_floor(&mut self) -> Result<(), StoreError> {
        self.ensure_open()?;
        let result = self.ensure_bound_reader_floor_inner();
        if let Err(error) = &result
            && !matches!(error, StoreError::ReaderFloorBlocked)
        {
            self.poisoned = true;
        }
        result
    }

    fn ensure_bound_reader_floor_inner(&mut self) -> Result<(), StoreError> {
        let _lock = self.lock_data_dir()?;
        match fs::symlink_metadata(self.data_dir.join(READER_ROLLBACK_INTENT)) {
            Ok(_) => return Err(StoreError::ReaderFloorBlocked),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let disk = load_hub_state(&self.data_dir)?;
        self.check_disk_transition(&disk.hub)?;
        let effective = disk.hub.floor.max(self.hub.floor);
        if effective == ReaderFloorLevel::Legacy {
            let Some(generation) = self.hub.restore_generation else {
                return Err(StoreError::ReaderFloor(
                    "restore generation is not established",
                ));
            };
            // Основной барьер пишется первым: даже обрыв до свидетельства оставляет
            // старый читатель без разбора нового `hub.toml`. Обычный переход даёт
            // только вторую версию; третья появляется лишь из уже durable primary.
            self.write_versioned_hub(generation, ReaderFloorLevel::V2)?;
            self.write_reader_floor_witness(ReaderFloorLevel::V2)?;
            self.hub = HubState {
                restore_generation: Some(generation),
                floor: ReaderFloorLevel::V2,
                floor_witness_synced: Some(ReaderFloorLevel::V2),
            };
            return Ok(());
        }
        let witness = if effective == ReaderFloorLevel::V4 {
            self.confirm_reader_floor_witness(disk.witness)?;
            disk.witness
        } else {
            if disk.witness != Some(effective) {
                self.write_reader_floor_witness(effective)?;
            } else {
                self.confirm_reader_floor_witness(Some(effective))?;
            }
            Some(effective)
        };
        self.hub = HubState {
            restore_generation: self.hub.restore_generation,
            floor: effective,
            floor_witness_synced: witness,
        };
        Ok(())
    }

    fn confirm_reader_floor_witness(
        &self,
        witness: Option<ReaderFloorLevel>,
    ) -> Result<(), StoreError> {
        if witness.is_some() && self.hub.floor_witness_synced != witness {
            #[cfg(test)]
            if self.fail_floor_confirm_sync {
                return Err(StoreError::ReaderFloor(
                    "injected witness sync confirmation failure",
                ));
            }
            sync_data_dir(&self.data_dir)?;
        }
        Ok(())
    }

    fn write_versioned_hub(
        &self,
        generation: Uuid,
        floor: ReaderFloorLevel,
    ) -> Result<(), StoreError> {
        let version = floor.version().ok_or(StoreError::ReaderFloor(
            "legacy metadata has no floor version",
        ))?;
        let bytes =
            format!("restore_generation = {{ version = {version}, uuid = \"{generation}\" }}\n");
        self.write_atomic_metadata(
            "hub",
            &self.data_dir.join("hub.toml"),
            bytes.as_bytes(),
            false,
        )
    }

    fn write_reader_floor_witness(&mut self, floor: ReaderFloorLevel) -> Result<(), StoreError> {
        #[cfg(test)]
        if self.fail_floor_witness {
            return Err(StoreError::ReaderFloor("injected witness write failure"));
        }
        let version = floor.version().ok_or(StoreError::ReaderFloor(
            "legacy metadata has no floor witness version",
        ))?;
        let bytes = format!("version = {version}\n");
        #[cfg(test)]
        let fail_after_rename = self.fail_floor_witness_after_rename;
        #[cfg(not(test))]
        let fail_after_rename = false;
        self.write_atomic_metadata(
            "floor",
            &self.data_dir.join(READER_FLOOR_WITNESS),
            bytes.as_bytes(),
            fail_after_rename,
        )?;
        self.hub.floor_witness_synced = Some(floor);
        Ok(())
    }

    fn write_atomic_metadata(
        &self,
        prefix: &str,
        target: &Path,
        bytes: &[u8],
        fail_after_rename: bool,
    ) -> Result<(), StoreError> {
        use std::os::unix::fs::OpenOptionsExt;
        let temporary = self
            .data_dir
            .join(format!(".{prefix}-{}.tmp", Uuid::now_v7()));
        let result = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .mode(0o600)
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, target)?;
            if fail_after_rename {
                return Err(io::Error::other("injected post-rename sync failure"));
            }
            sync_data_dir(&self.data_dir)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result.map_err(StoreError::from)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessIdentityState {
    Dead,
    Alive,
    Ambiguous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SjJournalProbe {
    Drained,
    Locked,
    Unfinished,
    Ambiguous,
}

struct RequestProbe {
    transmission: Option<String>,
    terminal: bool,
}

/// Проверяет журнал SJ только чтением: дерево без ссылок, замок не создаётся и
/// не ожидается, а снимок должен быть целым и полностью подтверждённым. Живые
/// запросы, незавершённые передачи и команды без исхода — незавершённая работа.
fn probe_sj_journal(dir: &Path) -> SjJournalProbe {
    let mut has_header = false;
    let mut has_ack = false;
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return SjJournalProbe::Ambiguous,
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => return SjJournalProbe::Ambiguous,
        };
        let name = match entry.file_name().into_string() {
            Ok(name) => name,
            Err(_) => return SjJournalProbe::Ambiguous,
        };
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => return SjJournalProbe::Ambiguous,
        };
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return SjJournalProbe::Ambiguous;
        }
        match name.as_str() {
            "header" => {
                if !file_type.is_file() {
                    return SjJournalProbe::Ambiguous;
                }
                has_header = true;
            }
            "ack" => {
                if !file_type.is_file() {
                    return SjJournalProbe::Ambiguous;
                }
                has_ack = true;
            }
            "lock" | "truncated" | "sealed" => {
                if !file_type.is_file() {
                    return SjJournalProbe::Ambiguous;
                }
            }
            "quarantine" => {
                if !file_type.is_dir() || !validate_plain_tree(&path, 4) {
                    return SjJournalProbe::Ambiguous;
                }
            }
            name if name.starts_with("seg-") && name.ends_with(".log") => {
                if !file_type.is_file() {
                    return SjJournalProbe::Ambiguous;
                }
            }
            _ => return SjJournalProbe::Ambiguous,
        }
    }
    if !has_header || !has_ack {
        return SjJournalProbe::Ambiguous;
    }
    match canterlot_journal::is_unlocked(dir) {
        Ok(true) => {}
        Ok(false) => return SjJournalProbe::Locked,
        Err(_) => return SjJournalProbe::Ambiguous,
    }
    match canterlot_journal::pending_truncation(dir) {
        Ok(Some(_)) => return SjJournalProbe::Unfinished,
        Ok(None) => {}
        Err(_) => return SjJournalProbe::Ambiguous,
    }
    let journal = match Journal::open_read_only(dir) {
        Ok(journal) => journal,
        Err(_) => return SjJournalProbe::Ambiguous,
    };
    if journal.incomplete() {
        return SjJournalProbe::Unfinished;
    }
    if journal.acked_seq() < journal.last_seq() {
        return SjJournalProbe::Unfinished;
    }
    let mut requests: BTreeMap<String, RequestProbe> = BTreeMap::new();
    let mut pending_transmissions: HashSet<(String, u32)> = HashSet::new();
    let mut from = journal.first_seq();
    while from <= journal.last_seq() {
        let records = match journal.read_from(from, MAX_MESSAGE_BYTES) {
            Ok(records) if !records.is_empty() => records,
            Ok(_) => return SjJournalProbe::Ambiguous,
            Err(_) => return SjJournalProbe::Ambiguous,
        };
        for record in records {
            from = from.max(record.seq.saturating_add(1));
            let Some(body) = RecordBody::decode(record.payload.as_slice())
                .ok()
                .and_then(|record| record.body)
            else {
                return SjJournalProbe::Ambiguous;
            };
            match body {
                record_body::Body::RequestOpened(opened) => {
                    requests.entry(opened.request_id).or_insert(RequestProbe {
                        transmission: None,
                        terminal: false,
                    });
                }
                record_body::Body::DecisionTransmissionStarted(started) => {
                    let entry = requests.entry(started.request_id).or_insert(RequestProbe {
                        transmission: None,
                        terminal: false,
                    });
                    if let Some(existing) = &entry.transmission {
                        if existing != &started.decision_id {
                            return SjJournalProbe::Ambiguous;
                        }
                    } else {
                        entry.transmission = Some(started.decision_id);
                    }
                }
                record_body::Body::DecisionApplied(applied) => {
                    if let Some(entry) = requests.get_mut(&applied.request_id)
                        && entry.transmission.as_deref() == Some(&applied.decision_id)
                    {
                        entry.terminal = true;
                    }
                }
                record_body::Body::DecisionUnconfirmed(unconfirmed) => {
                    if let Some(entry) = requests.get_mut(&unconfirmed.request_id)
                        && entry.transmission.as_deref() == Some(&unconfirmed.decision_id)
                    {
                        entry.terminal = true;
                    }
                }
                record_body::Body::DecisionNotApplied(not_applied) => {
                    if let Some(entry) = requests.get_mut(&not_applied.request_id)
                        && (not_applied.reason == "request_closed"
                            || entry.transmission.as_deref() == Some(&not_applied.decision_id))
                        && !matches!(
                            not_applied.reason.as_str(),
                            "already_transmitted" | "stale_generation" | "invalid_decision"
                        )
                    {
                        entry.terminal = true;
                    }
                }
                record_body::Body::RequestClosed(closed) => {
                    if let Some(entry) = requests.get_mut(&closed.request_id) {
                        entry.terminal = true;
                    }
                }
                record_body::Body::TransmissionStarted(started) => {
                    pending_transmissions.insert((started.command_id, started.dispatch_attempt));
                }
                record_body::Body::InputAccepted(done) => {
                    pending_transmissions.remove(&(done.command_id, done.dispatch_attempt));
                }
                record_body::Body::InputRejected(done) => {
                    pending_transmissions.remove(&(done.command_id, done.dispatch_attempt));
                }
                record_body::Body::AcceptanceUnconfirmed(done) => {
                    pending_transmissions.remove(&(done.command_id, done.dispatch_attempt));
                }
                _ => {}
            }
        }
    }
    if requests.values().any(|request| !request.terminal) || !pending_transmissions.is_empty() {
        return SjJournalProbe::Unfinished;
    }
    SjJournalProbe::Drained
}

fn validate_plain_tree(dir: &Path, depth: u8) -> bool {
    if depth == 0 {
        return false;
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return false,
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => return false,
        };
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => return false,
        };
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return false;
        }
        if file_type.is_dir() {
            if !validate_plain_tree(&path, depth - 1) {
                return false;
            }
        } else if !file_type.is_file() {
            return false;
        }
    }
    true
}

/// Сверяет номер и время старта процесса с `/proc`: отсутствие процесса или
/// другой старт того же номера доказывают смерть прежнего, неоднозначный
/// или нечитаемый экземпляр — неоднозначность. Нулевой номер без времени
/// старта — законное отсутствие процесса, а не смерть неизвестного.
fn process_identity_state(pid: u32, start_ticks: u64) -> ProcessIdentityState {
    if pid == 0 {
        return if start_ticks == 0 {
            ProcessIdentityState::Dead
        } else {
            ProcessIdentityState::Ambiguous
        };
    }
    if start_ticks == 0
        || start_ticks > i64::MAX as u64
        || i32::try_from(pid).ok().is_none_or(|pid| pid <= 0)
    {
        return ProcessIdentityState::Ambiguous;
    }
    let path = format!("/proc/{pid}/stat");
    classify_process_identity(start_ticks, fs::read_to_string(&path))
}

fn classify_process_identity(
    expected_ticks: u64,
    read: io::Result<String>,
) -> ProcessIdentityState {
    let text = match read {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return ProcessIdentityState::Dead;
        }
        Err(_) => return ProcessIdentityState::Ambiguous,
    };
    let Some((_, rest)) = text.rsplit_once(')') else {
        return ProcessIdentityState::Ambiguous;
    };
    let fields: Vec<_> = rest.split_whitespace().collect();
    if fields.len() <= 19 {
        return ProcessIdentityState::Ambiguous;
    }
    let state = fields[0];
    if !matches!(
        state,
        "R" | "S" | "D" | "T" | "t" | "W" | "X" | "x" | "Z" | "K" | "P" | "I"
    ) {
        return ProcessIdentityState::Ambiguous;
    }
    let Some(observed) = fields[19].parse::<u64>().ok() else {
        return ProcessIdentityState::Ambiguous;
    };
    if observed == 0 || observed > i64::MAX as u64 {
        return ProcessIdentityState::Ambiguous;
    }
    if observed != expected_ticks {
        return ProcessIdentityState::Dead;
    }
    if matches!(state, "Z" | "X" | "x") {
        ProcessIdentityState::Dead
    } else {
        ProcessIdentityState::Alive
    }
}

fn load_hub_state(data_dir: &Path) -> Result<LoadedHubState, StoreError> {
    let hub_text = match fs::read_to_string(data_dir.join("hub.toml")) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let witness_text = match fs::read_to_string(data_dir.join(READER_FLOOR_WITNESS)) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let hub = match hub_text.as_deref() {
        Some(text) => Some(parse_hub_file(text)?),
        None => None,
    };
    let witness = match witness_text.as_deref() {
        Some(text) => {
            let witness: ReaderFloorWitness = toml::from_str(text)?;
            Some(
                ReaderFloorLevel::from_version(witness.version)
                    .ok_or(StoreError::ReaderFloor("unsupported reader floor witness"))?,
            )
        }
        None => None,
    };
    let hub = match (hub, witness) {
        (None, None) => HubState::default(),
        (Some((_, ReaderFloorLevel::Legacy)), Some(_)) => {
            return Err(StoreError::ReaderFloor(
                "reader floor witness contradicts plain generation",
            ));
        }
        (Some((generation, ReaderFloorLevel::Legacy)), None) => HubState {
            restore_generation: generation,
            floor: ReaderFloorLevel::Legacy,
            floor_witness_synced: None,
        },
        (Some((_, floor)), Some(witness)) if witness > floor => {
            return Err(StoreError::ReaderFloor(
                "reader floor witness contradicts lower primary",
            ));
        }
        (Some((generation, floor)), _) => HubState {
            restore_generation: generation,
            floor,
            floor_witness_synced: None,
        },
        (None, Some(_)) => {
            return Err(StoreError::ReaderFloor(
                "reader floor witness exists without hub metadata",
            ));
        }
    };
    Ok(LoadedHubState { hub, witness })
}

fn parse_hub_file(text: &str) -> Result<(Option<Uuid>, ReaderFloorLevel), StoreError> {
    let table: toml::Table = toml::from_str(text)?;
    match table.get("restore_generation") {
        None => Ok((None, ReaderFloorLevel::Legacy)),
        Some(toml::Value::String(generation)) => {
            let generation = generation
                .parse::<Uuid>()
                .map_err(|_| StoreError::ReaderFloor("invalid restore generation UUID"))?;
            Ok((Some(generation), ReaderFloorLevel::Legacy))
        }
        Some(toml::Value::Table(generation)) => {
            if generation.len() != 2 {
                return Err(StoreError::ReaderFloor(
                    "versioned restore generation has unexpected fields",
                ));
            }
            let version = generation
                .get("version")
                .and_then(toml::Value::as_integer)
                .ok_or(StoreError::ReaderFloor(
                    "versioned restore generation has no version",
                ))?;
            let floor = u32::try_from(version)
                .ok()
                .and_then(ReaderFloorLevel::from_version)
                .ok_or(StoreError::ReaderFloor(
                    "unsupported restore generation version",
                ))?;
            let uuid = generation.get("uuid").and_then(toml::Value::as_str).ok_or(
                StoreError::ReaderFloor("versioned restore generation has no uuid"),
            )?;
            let uuid = uuid
                .parse::<Uuid>()
                .map_err(|_| StoreError::ReaderFloor("invalid restore generation UUID"))?;
            Ok((Some(uuid), floor))
        }
        Some(_) => Err(StoreError::ReaderFloor(
            "restore generation must be a string or table",
        )),
    }
}

/// Пачка записей при перезаписи квитанций: заметно меньше сегмента журнала, чтобы
/// перезапись не плодила лишние сегменты и не держала в памяти весь новый журнал.
const RECEIPTS_BATCH_BYTES: usize = 256 * 1024;
/// Предел числа записей в пачке: даже мелкие квитанции не собираются без границы.
const RECEIPTS_BATCH_RECORDS: usize = 1024;

/// Заполняет новый журнал квитанций в прежнем порядке: по `command_id`, с тем же
/// представлением записей. Сортировка нужна и проверкам, и восстановлению: номер
/// записи на диске не обязан совпадать с порядком индекса в памяти.
fn append_receipt_entries(journal: &mut Journal, live: &[ReceiptEntry]) -> Result<(), StoreError> {
    let mut entries: Vec<&ReceiptEntry> = live.iter().collect();
    entries.sort_by(|left, right| left.command_id.cmp(&right.command_id));
    let mut batch: Vec<Vec<u8>> = Vec::new();
    let mut bytes = 0usize;
    for entry in entries {
        let payload = toml::to_string(entry)?.into_bytes();
        if !batch.is_empty()
            && (bytes + payload.len() > RECEIPTS_BATCH_BYTES
                || batch.len() >= RECEIPTS_BATCH_RECORDS)
        {
            append_receipt_batch(journal, &mut batch)?;
            bytes = 0;
        }
        bytes += payload.len();
        batch.push(payload);
    }
    append_receipt_batch(journal, &mut batch)
}

/// Пишет накопленную пачку одной синхронизацией журнала. Пустую пачку не пишет:
/// `append_batch` отвергает пустой список.
fn append_receipt_batch(journal: &mut Journal, batch: &mut Vec<Vec<u8>>) -> Result<(), StoreError> {
    if batch.is_empty() {
        return Ok(());
    }
    let payloads: Vec<&[u8]> = batch.iter().map(Vec::as_slice).collect();
    journal.append_batch(&payloads)?;
    batch.clear();
    Ok(())
}

#[derive(Default, Serialize, Deserialize)]
struct CancelledStarts {
    executions: HashSet<Uuid>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    generations: HashMap<Uuid, HashSet<String>>,
}

pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    use std::os::unix::fs::OpenOptionsExt;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing parent"))?;
    let temporary = parent.join(format!(".snapshot-{}.tmp", Uuid::now_v7()));
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .mode(0o600)
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        File::open(parent)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    Ok(result?)
}

fn machine_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum InputControl {
    Cancel,
    Withdraw,
}

enum NativeInputOutcome {
    Rejected,
    Control { kind: InputControl, won: bool },
}

fn input_control_target(command: &Command) -> Option<(&str, u32, InputControl)> {
    match command.kind.as_ref()? {
        command::Kind::CancelInput(control) => Some((
            &control.target_command_id,
            control.target_dispatch_attempt,
            InputControl::Cancel,
        )),
        command::Kind::WithdrawInput(control) => Some((
            &control.target_command_id,
            control.target_dispatch_attempt,
            InputControl::Withdraw,
        )),
        _ => None,
    }
}

fn input_control_fact(body: record_body::Body) -> Option<(String, u32, InputControl, bool)> {
    use record_body::Body;
    match body {
        Body::CancelWon(fact) => Some((
            fact.command_id,
            fact.dispatch_attempt,
            InputControl::Cancel,
            true,
        )),
        Body::InputWithdrawn(fact) => Some((
            fact.command_id,
            fact.dispatch_attempt,
            InputControl::Withdraw,
            true,
        )),
        Body::CancelLost(fact) => Some((
            fact.command_id,
            fact.dispatch_attempt,
            InputControl::Cancel,
            false,
        )),
        Body::WithdrawRefused(fact) => Some((
            fact.command_id,
            fact.dispatch_attempt,
            InputControl::Withdraw,
            false,
        )),
        _ => None,
    }
}

pub(crate) fn delivery_outcome_key(body: &record_body::Body) -> Option<(&str, u32)> {
    use record_body::Body;
    match body {
        Body::DispatchDeferred(f) => Some((&f.command_id, f.dispatch_attempt)),
        Body::AcceptanceUnconfirmed(f) => Some((&f.command_id, f.dispatch_attempt)),
        Body::CancelLost(f) => Some((&f.command_id, f.dispatch_attempt)),
        Body::CancelWon(f) => Some((&f.command_id, f.dispatch_attempt)),
        Body::InputWithdrawn(f) => Some((&f.command_id, f.dispatch_attempt)),
        Body::CompactionStatus(f) if compaction_terminal(f.state) => {
            Some((&f.command_id, f.dispatch_attempt))
        }
        _ => None,
    }
}

pub(crate) fn compaction_terminal(state: i32) -> bool {
    use canterlot_proto::worker::v1::CompactionState;
    matches!(
        CompactionState::try_from(state),
        Ok(CompactionState::Completed
            | CompactionState::Failed
            | CompactionState::NotApplicable
            | CompactionState::Superseded
            | CompactionState::RejectedStale)
    )
}

fn receipt_id(raw: &str) -> String {
    Uuid::parse_str(raw).map_or_else(|_| raw.to_owned(), |id| id.to_string())
}

/// Пустое `execution_id` — команда уровня машины, ей нечего забывать вместе с разговором.
fn normalized_execution_id(raw: &str) -> Option<String> {
    (!raw.is_empty()).then(|| receipt_id(raw))
}

/// Каталоги обмена журнала квитанций; имена постоянные, чтобы открытие дочистило сбой.
const RECEIPTS_REWRITE: &str = "receipts.rewrite";
const RECEIPTS_PREVIOUS: &str = "receipts.previous";

/// Дочищает незавершённую перезапись журнала квитанций.
///
/// Сбой до первого `rename` оставляет старый журнал и временный каталог. Сбой между
/// `rename`‑ами оставляет оба журнала без `receipts`: новый уже дописан, поэтому он и
/// выбирается. Сбой после второго `rename` оставляет новый журнал и старый каталог.
fn recover_receipts_rewrite(data_dir: &Path) -> Result<(), StoreError> {
    let receipts = data_dir.join("receipts");
    let staging = data_dir.join(RECEIPTS_REWRITE);
    let previous = data_dir.join(RECEIPTS_PREVIOUS);
    if receipts.try_exists()? {
        remove_dir_if_exists(&staging)?;
        remove_dir_if_exists(&previous)?;
    } else if staging.try_exists()? {
        fs::rename(&staging, &receipts)?;
        sync_data_dir(data_dir)?;
        remove_dir_if_exists(&previous)?;
    } else if previous.try_exists()? {
        fs::rename(&previous, &receipts)?;
        sync_data_dir(data_dir)?;
    }
    Ok(())
}

fn remove_dir_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn sync_data_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

pub(crate) fn open_journal(path: &Path) -> Result<Journal, StoreError> {
    let options = JournalOptions::default();
    if path.join("header").try_exists()? {
        let (journal, report) = Journal::open(path, options)?;
        if let Some(tail) = report.corrupted_tail {
            // Оборванный хвост (незавершённый append) журнал пережил и продолжает;
            // запечатанный журнал вызывающий код откроет ошибкой.
            tracing::warn!(
                kind = "journal_tail_corrupted",
                journal = %path.file_name().unwrap_or_default().to_string_lossy(),
                journal_id = %journal.id().0,
                from_seq = tail.from_seq,
                bytes = tail.bytes,
                sealed = journal.is_sealed().is_some(),
                "journal tail was moved to quarantine"
            );
        }
        Ok(journal)
    } else {
        Ok(Journal::create(path, JournalId(Uuid::now_v7()), options)?)
    }
}

/// Журнал без получателя на хабе (inbox, квитанции, принадлежность): потерянный хвост
/// продолжается с той же нумерации, как и раньше. Сверять его не с кем, а записи этого
/// журнала не уходят в сеть.
pub(crate) fn open_local_journal(path: &Path) -> Result<Journal, StoreError> {
    let mut journal = open_journal(path)?;
    if journal.truncated_from().is_some() {
        tracing::warn!(
            kind = "journal_truncation_resumed",
            journal = %path.file_name().unwrap_or_default().to_string_lossy(),
            last_intact_seq = journal.truncated_from().unwrap_or_default(),
            "local journal continues after a lost tail"
        );
        journal.resolve_truncation(TruncationDecision::Resume)?;
    }
    Ok(journal)
}

#[derive(Clone, Copy)]
enum AppendBoundary {
    Inbox,
    Cj,
    Receipt,
    InboxAck,
    InboxCompact,
}

#[cfg(test)]
mod tests;

/// Факты задач на месте уходят только на соединение с `jobs_inplace_v1`: хаб без неё
/// отказал бы всей партии на незнакомой записи.
pub(crate) fn requires_jobs(record: &RecordBody) -> bool {
    matches!(
        &record.body,
        Some(
            record_body::Body::JobDispatched(_)
                | record_body::Body::JobWaitingLease(_)
                | record_body::Body::JobStarted(_)
                | record_body::Body::JobFinished(_)
        )
    )
}

/// Факты носителя (`runners_v1`): хаб без согласованной возможности отказал бы всей партии.
pub(crate) fn requires_runners(record: &RecordBody) -> bool {
    matches!(
        &record.body,
        Some(
            record_body::Body::SourceStaged(_)
                | record_body::Body::SourceStageFailed(_)
                | record_body::Body::OutputsCollected(_)
                | record_body::Body::OutputsCollectFailed(_)
                | record_body::Body::SourceCleaned(_)
        )
    )
}

pub(crate) fn requires_pilot(record: &RecordBody) -> bool {
    matches!(
        &record.body,
        Some(
            record_body::Body::LimitObserved(_)
                | record_body::Body::LimitReached(_)
                | record_body::Body::ProviderCredential(_)
                | record_body::Body::AttachmentReady(_)
                | record_body::Body::AttachmentFailed(_)
                | record_body::Body::BlockMedia(_)
        )
    )
}

// SJ уже открыт супервизором; читаем снимок без lock и без восстановления.
fn peek_sj_head(path: &Path, id: Uuid) -> Result<Option<RecordBody>, StoreError> {
    let journal = Journal::open_read_only(path)?;
    if journal.id().0 != id {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "journal id mismatch").into());
    }
    journal
        .read_from(journal.acked_seq().saturating_add(1), 0)?
        .into_iter()
        .next()
        .map(|record| Ok(RecordBody::decode(record.payload.as_slice())?))
        .transpose()
}
