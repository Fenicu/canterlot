use super::*;
use canterlot_proto::{go_native_execution, worker::v1::GoNativeExecutionBinding};

pub(super) const NATIVE_IDENTITY_VERSION: i64 = 2;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum NativeCommandKind {
    Start,
    Input,
    Steer,
    Compact,
}

/// В квитанции остаются только неизменяемые назначения, без текста и настроек ввода.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NativeAssignment {
    pub kind: NativeCommandKind,
    pub execution_id: String,
    // TOML хранит только знаковые целые, а протокол поддерживает весь диапазон u64.
    pub execution_generation: String,
    pub conversation_id: Option<String>,
    input_id: Option<String>,
    expected_running_command_id: Option<String>,
    // Каноническое сообщение привязки сохраняет все поля, включая полные u64.
    binding: Vec<u8>,
}

impl NativeCommandKind {
    pub fn from_command(cmd: &Command) -> Option<Self> {
        match cmd.kind.as_ref()? {
            command::Kind::GoNativeStart(_) => Some(Self::Start),
            command::Kind::GoNativeInput(_) => Some(Self::Input),
            command::Kind::GoNativeSteer(_) => Some(Self::Steer),
            command::Kind::GoNativeCompact(_) => Some(Self::Compact),
            _ => None,
        }
    }
}

impl NativeAssignment {
    pub fn from_command(cmd: &Command, kind: NativeCommandKind) -> Option<Self> {
        if !go_native_execution::valid_command(cmd) {
            return None;
        }
        let (binding, conversation, input, target) = match cmd.kind.as_ref()? {
            command::Kind::GoNativeStart(value) => (
                value.binding.as_ref()?,
                Some(value.start.as_ref()?.conversation_id.as_str()),
                None,
                None,
            ),
            command::Kind::GoNativeInput(value) => {
                let input = value.input.as_ref()?;
                (
                    value.binding.as_ref()?,
                    Some(input.conversation_id.as_str()),
                    Some(input.input_id.as_str()),
                    None,
                )
            }
            command::Kind::GoNativeSteer(value) => {
                let steer = value.steer.as_ref()?;
                (
                    value.binding.as_ref()?,
                    Some(steer.conversation_id.as_str()),
                    Some(steer.input_id.as_str()),
                    Some(steer.expected_running_command_id.as_str()),
                )
            }
            command::Kind::GoNativeCompact(value) => (value.binding.as_ref()?, None, None, None),
            _ => return None,
        };
        Some(Self {
            kind,
            execution_id: cmd.execution_id.clone(),
            execution_generation: cmd.execution_generation.to_string(),
            conversation_id: conversation.map(str::to_owned),
            input_id: input.map(str::to_owned),
            expected_running_command_id: target.map(str::to_owned),
            binding: binding.encode_to_vec(),
        })
    }

    pub fn matches_ownership(&self, owner: &canterlot_proto::worker::ipc::Ownership) -> bool {
        self.execution_id == owner.execution_id
            && self.execution_generation == owner.generation.to_string()
            && self.conversation_id.as_deref() == Some(owner.conversation_id.as_str())
            && self.valid_binding() == owner.go_native_binding
    }

    pub fn check_restore_generation(&self, generation: Option<Uuid>) -> Result<(), StoreError> {
        let binding = self
            .valid_binding()
            .ok_or(StoreError::ReaderFloor("invalid native receipt binding"))?;
        check_native_restore_generation(&binding, generation)
    }

    pub fn valid_binding(&self) -> Option<GoNativeExecutionBinding> {
        let binding = GoNativeExecutionBinding::decode(self.binding.as_slice()).ok()?;
        (go_native_execution::valid_binding(&binding) && binding.encode_to_vec() == self.binding)
            .then_some(binding)
    }

    pub fn valid(&self) -> bool {
        let valid_pin = |pin: &Option<String>| pin.as_deref().is_some_and(canonical_non_nil_uuid);
        canonical_non_nil_uuid(&self.execution_id)
            && self
                .execution_generation
                .parse::<u64>()
                .is_ok_and(|generation| {
                    generation > 0 && generation.to_string() == self.execution_generation
                })
            && self.valid_binding().is_some()
            && match self.kind {
                NativeCommandKind::Start => {
                    valid_pin(&self.conversation_id)
                        && self.input_id.is_none()
                        && self.expected_running_command_id.is_none()
                }
                NativeCommandKind::Input => {
                    valid_pin(&self.conversation_id)
                        && valid_pin(&self.input_id)
                        && self.expected_running_command_id.is_none()
                }
                NativeCommandKind::Steer => {
                    valid_pin(&self.conversation_id)
                        && valid_pin(&self.input_id)
                        && valid_pin(&self.expected_running_command_id)
                }
                NativeCommandKind::Compact => {
                    self.conversation_id.is_none()
                        && self.input_id.is_none()
                        && self.expected_running_command_id.is_none()
                }
            }
    }
}

pub(super) fn parse_identity(
    mut fields: BTreeMap<String, toml::Value>,
) -> Result<ReceiptIdentity, String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Rejected {
        kind: NativeCommandKind,
    }

    let form = take_identity_string(&mut fields, "type")?;
    let table = toml::Value::Table(fields.into_iter().collect());
    match form.as_str() {
        "native" => table
            .try_into()
            .map(|value| ReceiptIdentity::Native(Box::new(value))),
        "native_rejected" => table
            .try_into::<Rejected>()
            .map(|value| ReceiptIdentity::NativeRejected(value.kind)),
        _ => return Err("unknown native receipt identity type".into()),
    }
    .map_err(|error| error.to_string())
}

#[cfg(feature = "test-seams")]
mod continuity;
#[cfg(feature = "test-seams")]
pub(super) use continuity::{InputLineage, local_history_intact};

#[cfg(feature = "test-seams")]
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum InputReservation {
    Unreserved,
    First(u64),
    Uncertain,
}

// Три разных канонических сообщения. Не включаем отпечатки в диагностику.
#[cfg(feature = "test-seams")]
#[doc(hidden)]
#[derive(PartialEq)]
pub struct NativeInputIssuance {
    pub probe: canterlot_proto::worker::v1::GoNativeInputProbe,
    pub offer_id: String,
    pub attachment_epoch: u64,
    pub command_digest: Vec<u8>,
    pub binding_digest: Vec<u8>,
    pub delivery_digest: Vec<u8>,
}

#[cfg(feature = "test-seams")]
impl std::fmt::Debug for NativeInputIssuance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeInputIssuance")
            .finish_non_exhaustive()
    }
}

/// Локальный срез только для проверенного предложения. Не даёт права на повтор.
#[cfg(feature = "test-seams")]
#[doc(hidden)]
#[derive(Debug, PartialEq)]
pub enum NativeInputObservation {
    Unknown,
    PendingControl,
    RequiresSupervisor {
        cj: JournalCursor,
        sj: Uuid,
        inbox_seq: u64,
        issuance: Box<NativeInputIssuance>,
    },
    PreIpc {
        cj: JournalCursor,
        sj: Uuid,
        inbox_seq: Option<u64>,
        issuance: Box<NativeInputIssuance>,
    },
}

#[cfg(feature = "test-seams")]
impl WorkerStore {
    pub(crate) fn observe_retired_input(
        &self,
        command: &Command,
        journal: Uuid,
        authorization: NativeGoAdmissionAuthorized,
        issuance: Box<NativeInputIssuance>,
        reservation: InputReservation,
    ) -> Result<NativeInputObservation, StoreError> {
        use NativeInputObservation::*;
        self.ensure_open()?;
        let lock = File::open(&self.data_dir)?;
        if rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err()
            || self.opening != authorization.opening
            || !self.input_history_intact(command)?
        {
            return Ok(Unknown);
        }
        self.check_native_admission(authorization)?;
        self.check_native_cj_writable()?;
        if !self.deferred_native.is_empty() || !self.native_input_owner_current(command, journal) {
            return Ok(Unknown);
        }
        let Some(identity) = NativeAssignment::from_command(command, NativeCommandKind::Input)
        else {
            return Ok(Unknown);
        };
        let execution = Uuid::parse_str(&command.execution_id)?;
        if !self
            .ownership
            .get(execution)
            .is_some_and(|owner| identity.matches_ownership(owner))
            || self.native_start_cancelled(execution, command.execution_generation)
        {
            return Ok(Unknown);
        }
        let id = &command.command_id;
        let attempt = command.dispatch_attempt;
        if self.forgotten.contains_key(id) || self.index.iter().any(|(other, receipt)| {
            other != id && matches!(&receipt.identity, Some(ReceiptIdentity::Native(existing))
                if existing.kind == NativeCommandKind::Input && existing.input_id == identity.input_id)
        }) {
            return Ok(Unknown);
        }
        let receipt = if let Some(entry) = self.index.get(id) {
            if entry.attempt != attempt
                || !matches!(&entry.identity, Some(ReceiptIdentity::Native(existing)) if **existing == identity)
            {
                return Ok(Unknown);
            }
            if entry.transmitted
                || entry.terminal
                || !entry.native_input_control.is_empty()
                || !self.native_dispatch_allowed_locked(command, authorization)?
            {
                return Ok(Unknown);
            }
            entry.inbox_seq.map(|seq| (seq, entry.native_handoff))
        } else {
            None
        };
        if self.conflicting_input_history(command)? {
            return Ok(Unknown);
        }
        if !self.pending_native_input_controls(command)?.is_empty() {
            return Ok(PendingControl);
        }
        // Завершённое управление уже исчезло из очереди, а его исход
        // может быть подтверждён и удалён из CJ.
        for record in self
            .inbox
            .read_from(self.inbox.first_seq(), continuity::MAX_BYTES as usize)?
        {
            let prior = Command::decode(record.payload.as_slice())?;
            if prior.execution_id == command.execution_id
                && prior.execution_generation == command.execution_generation
                && (matches!(prior.kind, Some(command::Kind::StopExecution(_)))
                    || input_control_target(&prior)
                        .is_some_and(|(target, n, _)| target == id && n == attempt))
            {
                return Ok(Unknown);
            }
        }
        let cj = self.cj_cursor()?;
        Ok(match (receipt, reservation) {
            (None | Some((_, false)), InputReservation::Unreserved) => PreIpc {
                cj,
                sj: journal,
                inbox_seq: receipt.map(|(seq, _)| seq),
                issuance,
            },
            (Some((inbox_seq, true)), InputReservation::First(seq)) if seq == inbox_seq => {
                RequiresSupervisor {
                    cj,
                    sj: journal,
                    inbox_seq,
                    issuance,
                }
            }
            _ => Unknown,
        })
    }

    // В том числе локальный проигрыш отмены: он не закрывает обычную
    // доставку, но уже не позволяет доказывать отсутствие предыдущей попытки.
    fn conflicting_input_history(&self, command: &Command) -> Result<bool, StoreError> {
        use record_body::Body;
        for record in self.cj_records_from(self.cj.first_seq(), continuity::MAX_BYTES as usize)? {
            let Some(body) = record.body.and_then(|record| record.body) else {
                return Ok(true);
            };
            let id = &command.command_id;
            if delivery_outcome_key(&body).is_some_and(|(target, _)| target == id) {
                return Ok(true);
            }
            if match body {
                Body::ExecutionState(f) => {
                    f.execution_id == command.execution_id
                        && f.generation == command.execution_generation
                        && matches!(f.state.as_str(), "stopped" | "failed" | "owner_lost")
                }
                Body::TransmissionStarted(f) => f.command_id == *id,
                Body::CommandRejected(f) => f.command_id == *id,
                Body::InputAccepted(f) => f.command_id == *id,
                Body::InputRejected(f) => f.command_id == *id,
                Body::CommandStored(f) => {
                    f.command_id == *id
                        && (f.dispatch_attempt != command.dispatch_attempt
                            || !self.index.contains_key(id))
                }
                other => input_control_fact(other).is_some_and(|(target, _, _, _)| target == *id),
            } {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
