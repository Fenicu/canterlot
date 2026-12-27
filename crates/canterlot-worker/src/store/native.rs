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

/// Локальный срез только для проверенного предложения. Не даёт права на повтор.
#[cfg(feature = "test-seams")]
#[doc(hidden)]
#[derive(Debug, PartialEq)]
pub enum NativeInputObservation {
    Unknown,
    PendingControl,
    RequiresSupervisor,
    PreIpc {
        cj: JournalCursor,
        sj: Uuid,
        inbox_seq: Option<u64>,
    },
}

#[cfg(feature = "test-seams")]
impl WorkerStore {
    pub(crate) fn observe_retired_input(
        &self,
        command: &Command,
        journal: Uuid,
        authorization: NativeGoAdmissionAuthorized,
    ) -> Result<NativeInputObservation, StoreError> {
        use NativeInputObservation::*;
        self.ensure_open()?;
        let _lock = self.lock_data_dir()?;
        self.check_native_admission(authorization)?;
        self.check_native_cj_writable()?;
        if self.opening != authorization.opening
            || !self.deferred_native.is_empty()
            || !self.native_input_owner_current(command, journal)
        {
            return Ok(Unknown);
        }
        for (dir, log) in [
            ("cj", &self.cj),
            ("inbox", &self.inbox),
            ("receipts", &self.receipts),
        ] {
            if log.is_sealed().is_some()
                || log.truncated_from().is_some()
                || canterlot_journal::journal_id(&self.data_dir.join(dir))? != log.id()
            {
                return Ok(Unknown);
            }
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
        let inbox_seq = if let Some(entry) = self.index.get(id) {
            if entry.attempt != attempt
                || !matches!(&entry.identity, Some(ReceiptIdentity::Native(existing)) if **existing == identity)
            {
                return Ok(Unknown);
            }
            if entry.native_handoff || entry.transmitted {
                return Ok(RequiresSupervisor);
            }
            if !entry.native_input_control.is_empty()
                || !self.native_dispatch_allowed_locked(command, authorization)?
            {
                return Ok(Unknown);
            }
            entry.inbox_seq
        } else {
            None
        };
        if self.delivery_is_closed(id, attempt)? {
            return Ok(Unknown);
        }
        if !self.pending_native_input_controls(command)?.is_empty() {
            return Ok(PendingControl);
        }
        Ok(PreIpc {
            cj: self.cj_cursor()?,
            sj: journal,
            inbox_seq,
        })
    }
}
