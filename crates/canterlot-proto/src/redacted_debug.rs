use std::fmt;

use crate::worker::v1::{Accepted, Command, DeliverInput, Hello, SteerInput, TextBlock, command};

impl fmt::Debug for Hello {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hello")
            .field("machine_id", &self.machine_id)
            .field("connection_id", &self.connection_id)
            .field("protocol_version", &self.protocol_version)
            .field("stream_kind", &self.stream_kind)
            .field("optional_capabilities", &self.optional_capabilities)
            .field("has_data_incarnation", &self.data_incarnation.is_some())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for Accepted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Accepted")
            .field("restore_generation", &self.restore_generation)
            .field("committed", &self.committed)
            .field("capabilities", &self.capabilities)
            .field("hub_version", &self.hub_version)
            .field("has_data_incarnation", &self.data_incarnation.is_some())
            .finish()
    }
}

impl fmt::Debug for TextBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextBlock")
            .field("text_bytes", &self.text.len())
            .finish()
    }
}

impl fmt::Debug for DeliverInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeliverInput")
            .field("input_id", &self.input_id)
            .field("conversation_id", &self.conversation_id)
            .field("content", &self.content)
            .field("merge_branches", &self.merge_branches.len())
            .field("direct_owner_input", &self.direct_owner_input)
            .finish()
    }
}

impl fmt::Debug for SteerInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SteerInput")
            .field("input_id", &self.input_id)
            .field("conversation_id", &self.conversation_id)
            .field("content", &self.content)
            .field(
                "expected_running_command_id",
                &self.expected_running_command_id,
            )
            .finish()
    }
}

impl fmt::Debug for Command {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Command")
            .field("command_id", &self.command_id)
            .field("dispatch_attempt", &self.dispatch_attempt)
            .field("execution_id", &self.execution_id)
            .field("execution_generation", &self.execution_generation)
            .field("kind", &self.kind)
            .finish()
    }
}

impl fmt::Debug for command::Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DeliverInput(input) => f.debug_tuple("DeliverInput").field(input).finish(),
            Self::CancelInput(input) => f.debug_tuple("CancelInput").field(input).finish(),
            Self::WithdrawInput(input) => f.debug_tuple("WithdrawInput").field(input).finish(),
            Self::Interrupt(input) => f.debug_tuple("Interrupt").field(input).finish(),
            Self::CompactSession(input) => f.debug_tuple("CompactSession").field(input).finish(),
            Self::RemoveWorktree(input) => f.debug_tuple("RemoveWorktree").field(input).finish(),
            Self::StartExecution(input) => f.debug_tuple("StartExecution").field(input).finish(),
            Self::DeliverDecision(input) => f.debug_tuple("DeliverDecision").field(input).finish(),
            Self::StopExecution(input) => f.debug_tuple("StopExecution").field(input).finish(),
            Self::ResolveOwnerLost(input) => {
                f.debug_tuple("ResolveOwnerLost").field(input).finish()
            }
            Self::SteerInput(input) => f.debug_tuple("SteerInput").field(input).finish(),
            Self::RevokeSecret(input) => f.debug_tuple("RevokeSecret").field(input).finish(),
            Self::GoalCommand(input) => f
                .debug_struct("GoalCommand")
                .field("action", &input.action)
                .finish_non_exhaustive(),
            Self::StartInPlaceJob(input) => f.debug_tuple("StartInPlaceJob").field(input).finish(),
            Self::CancelInPlaceJob(input) => {
                f.debug_tuple("CancelInPlaceJob").field(input).finish()
            }
            Self::StageSource(input) => f.debug_tuple("StageSource").field(input).finish(),
            Self::CollectOutputs(input) => f.debug_tuple("CollectOutputs").field(input).finish(),
            Self::CleanupSource(input) => f.debug_tuple("CleanupSource").field(input).finish(),
            Self::OwnerJobFinished(input) => {
                f.debug_tuple("OwnerJobFinished").field(input).finish()
            }
            // Адрес и открытый ключ: секретов в команде нет.
            Self::AttachRunner(input) => f.debug_tuple("AttachRunner").field(input).finish(),
            // Только опознавательные id тредов: ни путей, ни текста разговора.
            Self::ForgetConversation(input) => {
                f.debug_tuple("ForgetConversation").field(input).finish()
            }
            Self::GuardedStart(input) => f.debug_tuple("GuardedStart").field(input).finish(),
            Self::GuardedInput(input) => f.debug_tuple("GuardedInput").field(input).finish(),
            Self::GoStart(input) => f.debug_tuple("GoStart").field(input).finish(),
            Self::GoInput(input) => f.debug_tuple("GoInput").field(input).finish(),
            Self::GoSteer(input) => f.debug_tuple("GoSteer").field(input).finish(),
            Self::GoNativeStart(input) => f.debug_tuple("GoNativeStart").field(input).finish(),
            Self::GoNativeInput(input) => f.debug_tuple("GoNativeInput").field(input).finish(),
            Self::GoNativeSteer(input) => f.debug_tuple("GoNativeSteer").field(input).finish(),
            Self::GoNativeCompact(input) => f.debug_tuple("GoNativeCompact").field(input).finish(),
        }
    }
}

// Привязка защищённой команды: сырых дайджестов и идентификатора ребёнка в
// отладочный вывод не идёт, только длины.
impl fmt::Debug for crate::worker::v1::NativeChildBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeChildBinding")
            .field(
                "child_conversation_id_bytes",
                &self.child_conversation_id.len(),
            )
            .field("recipe_sha256_bytes", &self.recipe_sha256.len())
            .field("payload_sha256_bytes", &self.payload_sha256.len())
            .finish()
    }
}

// Вложенный запуск несёт пути и текст инструкций: в вывод идут только
// присутствие и длины, а не значения производного Debug запуска.
impl fmt::Debug for crate::worker::v1::GuardedStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuardedStart")
            .field("binding", &self.binding)
            .field("start_present", &self.start.is_some())
            .field(
                "workdir_bytes",
                &self.start.as_ref().map_or(0, |start| start.workdir.len()),
            )
            .field(
                "instructions_text_bytes",
                &self
                    .start
                    .as_ref()
                    .and_then(|start| start.instructions.as_ref())
                    .map_or(0, |instructions| instructions.text.len()),
            )
            .finish()
    }
}

// Вложенный ввод описывает только свой вручную закрытый Debug: текст и
// инструкции в вывод не попадают, сырая привязка — только длинами.
impl fmt::Debug for crate::worker::v1::GuardedInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GuardedInput")
            .field("binding", &self.binding)
            .field("input", &self.input)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GoUsagePoll {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoUsagePoll")
            .field("account_bytes", &self.account.len())
            .field("profile_id_bytes", &self.profile_id.len())
            .field("binding_revision_bytes", &self.binding_revision.len())
            .field("attempt", &self.attempt)
            .field("restore_generation_bytes", &self.restore_generation.len())
            .field("connection_id_bytes", &self.connection_id.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GoUsagePollResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoUsagePollResult")
            .field("account_bytes", &self.account.len())
            .field("profile_id_bytes", &self.profile_id.len())
            .field("binding_revision_bytes", &self.binding_revision.len())
            .field("attempt", &self.attempt)
            .field("restore_generation_bytes", &self.restore_generation.len())
            .field("connection_id_bytes", &self.connection_id.len())
            .field("success_present", &self.success.is_some())
            .field("failure_present", &self.failure.is_some())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::NamedGoCommandOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NamedGoCommandOutcome")
            .field("command_id_bytes", &self.command_id.len())
            .field("dispatch_attempt", &self.dispatch_attempt)
            .field("restore_generation_bytes", &self.restore_generation.len())
            .field("connection_id_bytes", &self.connection_id.len())
            .field("kind", &self.kind)
            .field("reason_bytes", &self.reason.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::NativeGoCommandOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeGoCommandOutcome")
            .field("command_id_bytes", &self.command_id.len())
            .field("dispatch_attempt", &self.dispatch_attempt)
            .field("restore_generation_bytes", &self.restore_generation.len())
            .field("connection_id_bytes", &self.connection_id.len())
            .field("kind", &self.kind)
            .field("reason_bytes", &self.reason.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GoExecutionBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoExecutionBinding")
            .field("account_bytes", &self.account.len())
            .field("profile_id_bytes", &self.profile_id.len())
            .field("binding_revision_bytes", &self.binding_revision.len())
            .field("harness_bytes", &self.harness.len())
            .field("model_bytes", &self.model.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GoStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use prost::Message;
        f.debug_struct("GoStart")
            .field("binding", &self.binding)
            .field("start_present", &self.start.is_some())
            .field(
                "start_bytes",
                &self.start.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .field(
                "workdir_bytes",
                &self.start.as_ref().map_or(0, |start| start.workdir.len()),
            )
            .field(
                "instructions_text_bytes",
                &self
                    .start
                    .as_ref()
                    .and_then(|start| start.instructions.as_ref())
                    .map_or(0, |instructions| instructions.text.len()),
            )
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GoInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use crate::worker::v1::content_block;
        use prost::Message;
        let text_bytes: usize = self
            .input
            .as_ref()
            .map(|input| {
                input
                    .content
                    .iter()
                    .map(|block| match &block.block {
                        Some(content_block::Block::Text(text)) => text.text.len(),
                        Some(content_block::Block::Attachment(_)) | None => 0,
                    })
                    .sum()
            })
            .unwrap_or(0);
        f.debug_struct("GoInput")
            .field("binding", &self.binding)
            .field("input_present", &self.input.is_some())
            .field(
                "input_bytes",
                &self.input.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .field("text_bytes", &text_bytes)
            .field(
                "settings_present",
                &self
                    .input
                    .as_ref()
                    .is_some_and(|input| input.settings.is_some()),
            )
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GoSteer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use crate::worker::v1::content_block;
        use prost::Message;
        let text_bytes: usize = self
            .steer
            .as_ref()
            .map(|steer| {
                steer
                    .content
                    .iter()
                    .map(|block| match &block.block {
                        Some(content_block::Block::Text(text)) => text.text.len(),
                        Some(content_block::Block::Attachment(_)) | None => 0,
                    })
                    .sum()
            })
            .unwrap_or(0);
        f.debug_struct("GoSteer")
            .field("binding", &self.binding)
            .field("steer_present", &self.steer.is_some())
            .field(
                "steer_bytes",
                &self.steer.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .field("text_bytes", &text_bytes)
            .field(
                "settings_present",
                &self
                    .steer
                    .as_ref()
                    .is_some_and(|steer| steer.settings.is_some()),
            )
            .field(
                "expected_running_command_id_bytes",
                &self
                    .steer
                    .as_ref()
                    .map_or(0, |steer| steer.expected_running_command_id.len()),
            )
            .finish()
    }
}

// Конверт защищённого запуска: ни nonce, ни дайджестов внутри команды, ни
// путей локальных параметров в вывод не идёт, только размеры.
impl fmt::Debug for crate::worker::ipc::GuardedStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use prost::Message;
        f.debug_struct("GuardedStart")
            .field(
                "command_bytes",
                &self.command.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .field("grant_nonce_bytes", &self.grant_nonce.len())
            .field("start_cli_present", &self.start_cli.is_some())
            .field(
                "start_cli_workdir_bytes",
                &self
                    .start_cli
                    .as_ref()
                    .map_or(0, |start_cli| start_cli.workdir.len()),
            )
            .finish()
    }
}

// Конверт защищённого ввода: ни nonce, ни дайджестов внутри команды в вывод
// не идёт, только размеры.
impl fmt::Debug for crate::worker::ipc::GuardedInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use prost::Message;
        f.debug_struct("GuardedInput")
            .field(
                "command_bytes",
                &self.command.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .field("grant_nonce_bytes", &self.grant_nonce.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GoNativeExecutionBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoNativeExecutionBinding")
            .field("profile_name_bytes", &self.profile_name.len())
            .field("harness_bytes", &self.harness.len())
            .field("native_profile_id_bytes", &self.native_profile_id.len())
            .field("native_revision_bytes", &self.native_revision.len())
            .field("usage_source_bytes", &self.usage_source.len())
            .field("source_profile_id_bytes", &self.source_profile_id.len())
            .field(
                "source_binding_revision_bytes",
                &self.source_binding_revision.len(),
            )
            .field("account_revision", &self.account_revision)
            .field("pair_generation", &self.pair_generation)
            .field("approval_request_id_bytes", &self.approval_request_id.len())
            .field("restore_generation_bytes", &self.restore_generation.len())
            .field("target_machine_id_bytes", &self.target_machine_id.len())
            .field("model_bytes", &self.model.len())
            .field("pricing", &self.pricing)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GoNativeStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use prost::Message;
        f.debug_struct("GoNativeStart")
            .field("binding", &self.binding)
            .field("start_present", &self.start.is_some())
            .field(
                "start_bytes",
                &self.start.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .field(
                "workdir_bytes",
                &self.start.as_ref().map_or(0, |start| start.workdir.len()),
            )
            .field(
                "instructions_text_bytes",
                &self
                    .start
                    .as_ref()
                    .and_then(|start| start.instructions.as_ref())
                    .map_or(0, |instructions| instructions.text.len()),
            )
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GoNativeInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use crate::worker::v1::content_block;
        use prost::Message;
        let text_bytes: usize = self
            .input
            .as_ref()
            .map(|input| {
                input
                    .content
                    .iter()
                    .map(|block| match &block.block {
                        Some(content_block::Block::Text(text)) => text.text.len(),
                        Some(content_block::Block::Attachment(_)) | None => 0,
                    })
                    .sum()
            })
            .unwrap_or(0);
        f.debug_struct("GoNativeInput")
            .field("binding", &self.binding)
            .field("input_present", &self.input.is_some())
            .field(
                "input_bytes",
                &self.input.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .field("text_bytes", &text_bytes)
            .field(
                "settings_present",
                &self
                    .input
                    .as_ref()
                    .is_some_and(|input| input.settings.is_some()),
            )
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GoNativeSteer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use crate::worker::v1::content_block;
        use prost::Message;
        let text_bytes: usize = self
            .steer
            .as_ref()
            .map(|steer| {
                steer
                    .content
                    .iter()
                    .map(|block| match &block.block {
                        Some(content_block::Block::Text(text)) => text.text.len(),
                        Some(content_block::Block::Attachment(_)) | None => 0,
                    })
                    .sum()
            })
            .unwrap_or(0);
        f.debug_struct("GoNativeSteer")
            .field("binding", &self.binding)
            .field("steer_present", &self.steer.is_some())
            .field(
                "steer_bytes",
                &self.steer.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .field("text_bytes", &text_bytes)
            .field(
                "settings_present",
                &self
                    .steer
                    .as_ref()
                    .is_some_and(|steer| steer.settings.is_some()),
            )
            .field(
                "expected_running_command_id_bytes",
                &self
                    .steer
                    .as_ref()
                    .map_or(0, |steer| steer.expected_running_command_id.len()),
            )
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GoNativeCompact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoNativeCompact")
            .field("binding", &self.binding)
            .field("compact_present", &self.compact.is_some())
            .finish()
    }
}

impl fmt::Debug for crate::worker::ipc::GoStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use prost::Message;
        f.debug_struct("GoStart")
            .field("binding", &self.binding)
            .field("start_present", &self.start.is_some())
            .field(
                "start_bytes",
                &self.start.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .field(
                "start_workdir_bytes",
                &self.start.as_ref().map_or(0, |start| start.workdir.len()),
            )
            .field("command_present", &self.command.is_some())
            .field(
                "command_bytes",
                &self.command.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .finish()
    }
}

impl fmt::Debug for crate::worker::ipc::GoDeliver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoDeliver")
            .field("binding", &self.binding)
            .field("deliver", &self.deliver)
            .finish()
    }
}

impl fmt::Debug for crate::worker::ipc::GoNativeStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use prost::Message;
        f.debug_struct("GoNativeStart")
            .field("binding", &self.binding)
            .field("start_present", &self.start.is_some())
            .field(
                "start_bytes",
                &self.start.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .field(
                "start_workdir_bytes",
                &self.start.as_ref().map_or(0, |start| start.workdir.len()),
            )
            .field("command_present", &self.command.is_some())
            .field(
                "command_bytes",
                &self.command.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .finish()
    }
}

impl fmt::Debug for crate::worker::ipc::GoNativeDeliver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoNativeDeliver")
            .field("binding", &self.binding)
            .field("deliver", &self.deliver)
            .finish()
    }
}

impl fmt::Debug for crate::worker::ipc::GoNativeCompact {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use prost::Message;
        f.debug_struct("GoNativeCompact")
            .field("binding", &self.binding)
            .field("compact_present", &self.compact.is_some())
            .field(
                "compact_command_id_bytes",
                &self
                    .compact
                    .as_ref()
                    .map_or(0, |compact| compact.command_id.len()),
            )
            .field(
                "compact_dispatch_attempt",
                &self
                    .compact
                    .as_ref()
                    .map_or(0, |compact| compact.dispatch_attempt),
            )
            .field("command_present", &self.command.is_some())
            .field(
                "command_bytes",
                &self.command.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .finish()
    }
}

// Команда и значения окружения задачи — данные владельца: в логи идут только размеры и имена.
impl fmt::Debug for crate::worker::v1::StartInPlaceJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.env.iter().map(|var| var.name.as_str()).collect();
        f.debug_struct("StartInPlaceJob")
            .field("job_id", &self.job_id)
            .field("attempt", &self.attempt)
            .field("workdir", &self.workdir)
            .field("shell_bytes", &self.shell.len())
            .field("env_names", &names)
            .field("timeout_seconds", &self.timeout_seconds)
            .field("lease", &self.lease)
            .finish()
    }
}

// Вывод команды: в логи идут только размеры.
impl fmt::Debug for crate::worker::v1::OpenCodeLoginState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenCodeLoginState")
            .field("request_id", &self.request_id)
            .field("state", &self.state)
            .field("url_bytes", &self.url.len())
            .field("user_code_bytes", &self.user_code.len())
            .field("expires_at_ms", &self.expires_at_ms)
            .field("account_label", &self.account_label)
            .field("reason", &self.reason)
            .finish()
    }
}

// Вывод команды: в логи идут только размеры.
impl fmt::Debug for crate::worker::v1::JobLogChunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobLogChunk")
            .field("job_id", &self.job_id)
            .field("attempt", &self.attempt)
            .field("offset", &self.offset)
            .field("data_bytes", &self.data.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::JobFinished {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobFinished")
            .field("job_id", &self.job_id)
            .field("attempt", &self.attempt)
            .field("outcome", &self.outcome)
            .field("exit_code", &self.exit_code)
            .field("duration_ms", &self.duration_ms)
            .field("log_bytes", &self.log_bytes)
            .field("tail_bytes", &self.tail.len())
            .field("truncated", &self.truncated)
            .finish()
    }
}

// Текст цели — данные владельца: в логи не попадает.
impl fmt::Debug for crate::worker::v1::GoalCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoalCommand")
            .field("action", &self.action)
            .field("objective_bytes", &self.objective.len())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for crate::worker::ipc::GoalRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoalRequest")
            .field("action", &self.action)
            .field("objective_bytes", &self.objective.len())
            .field("command_id", &self.command_id)
            .field("dispatch_attempt", &self.dispatch_attempt)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for crate::worker::v1::GoalChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoalChanged")
            .field("execution_id", &self.execution_id)
            .field("generation", &self.generation)
            .field("set", &self.goal.is_some())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::WorktreeSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorktreeSpec")
            .field("source_workdir_bytes", &self.source_workdir.len())
            .field("branch_bytes", &self.branch.len())
            .field("base_bytes", &self.base.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::RemoveWorktree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoveWorktree")
            .field("source_workdir_bytes", &self.source_workdir.len())
            .field("path_bytes", &self.path.len())
            .field("branch_bytes", &self.branch.len())
            .field("force", &self.force)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GitCommit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitCommit")
            .field("subject_bytes", &self.subject.len())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for crate::worker::v1::GitFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitFile")
            .field("path_bytes", &self.path.len())
            .field("status", &self.status)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GitFacts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitFacts")
            .field("available", &self.available)
            .field("dirty", &self.dirty)
            .field("truncated", &self.truncated)
            .field("commits", &self.commits.len())
            .field("files", &self.files.len())
            .field("merges", &self.merges)
            .finish_non_exhaustive()
    }
}

/// Имя ветки — уровень сообщения, как пути: в отладочный вывод идёт только длина.
impl fmt::Debug for crate::worker::v1::BranchMerge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BranchMerge")
            .field("branch_bytes", &self.branch.len())
            .field("unmerged", &self.unmerged)
            .field("missing", &self.missing)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for crate::worker::v1::SuggestWorkdirs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SuggestWorkdirs")
            .field("request_id", &self.request_id)
            .field("path_bytes", &self.path.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::WorkdirSuggestions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkdirSuggestions")
            .field("request_id", &self.request_id)
            .field("directories", &self.directories.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::ProbePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProbePath")
            .field("request_id", &self.request_id)
            .field("path_bytes", &self.path.len())
            .field("read_head_bytes", &self.read_head_bytes)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::PathProbeExists {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PathProbeExists")
            .field("size", &self.size)
            .field("mtime_ms", &self.mtime_ms)
            .field("head_bytes", &self.head.len())
            .field("head_omitted", &self.head_omitted)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::DiskHotspot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiskHotspot")
            .field("path_bytes", &self.path.len())
            .field("kind", &self.kind)
            .field("bytes", &self.bytes)
            .field("incremental_bytes", &self.incremental_bytes)
            .field("newest_ms", &self.newest_ms)
            .field("measured_at_ms", &self.measured_at_ms)
            .field("conversation_id", &self.conversation_id)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::ReadOwnerInstructions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadOwnerInstructions")
            .field("request_id", &self.request_id)
            .field("kind", &self.kind)
            .field("project_bytes", &self.project.len())
            .field("name_bytes", &self.name.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::OwnerInstructionsOverview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnerInstructionsOverview")
            .field("request_id", &self.request_id)
            .field("files", &self.files.len())
            .field("projects", &self.projects.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::OwnerInstructionsFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnerInstructionsFile")
            .field("request_id", &self.request_id)
            .field("kind", &self.kind)
            .field("present", &self.present)
            .field("reason", &self.reason)
            .field("content_bytes", &self.content.len())
            .field("files", &self.files.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::WriteOwnerInstructions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WriteOwnerInstructions")
            .field("request_id", &self.request_id)
            .field("kind", &self.kind)
            .field("base_digest", &self.base_digest)
            .field("content_bytes", &self.content.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::ProjectInstructionsRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProjectInstructionsRequest")
            .field("request_id", &self.request_id)
            .field("op", &self.op)
            .field("workdir_bytes", &self.workdir.len())
            .field("file_id", &self.file_id)
            .field("base_digest", &self.base_digest)
            .field("content_bytes", &self.content.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::ProjectInstructionsReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProjectInstructionsReply")
            .field("request_id", &self.request_id)
            .field("op", &self.op)
            .field("root_bytes", &self.root.len())
            .field("files", &self.files.len())
            .field(
                "present",
                &self.file.as_ref().is_some_and(|file| file.present),
            )
            .field("content_bytes", &self.content.len())
            .field("code", &self.code)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::BlockDelta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockDelta")
            .field("append_bytes", &self.append.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::BlockFinal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockFinal")
            .field("text_bytes", &self.text.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::ipc::Deliver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use crate::worker::v1::content_block;
        use prost::Message;

        let text_bytes: usize = match self
            .command
            .as_ref()
            .and_then(|command| command.kind.as_ref())
        {
            Some(command::Kind::DeliverInput(input)) => input
                .content
                .iter()
                .map(|block| match &block.block {
                    Some(content_block::Block::Text(text)) => text.text.len(),
                    Some(content_block::Block::Attachment(_)) | None => 0,
                })
                .sum(),
            Some(command::Kind::GoInput(go)) => go
                .input
                .as_ref()
                .map(|input| {
                    input
                        .content
                        .iter()
                        .map(|block| match &block.block {
                            Some(content_block::Block::Text(text)) => text.text.len(),
                            Some(content_block::Block::Attachment(_)) | None => 0,
                        })
                        .sum()
                })
                .unwrap_or(0),
            Some(command::Kind::GoSteer(go)) => go
                .steer
                .as_ref()
                .map(|steer| {
                    steer
                        .content
                        .iter()
                        .map(|block| match &block.block {
                            Some(content_block::Block::Text(text)) => text.text.len(),
                            Some(content_block::Block::Attachment(_)) | None => 0,
                        })
                        .sum()
                })
                .unwrap_or(0),
            Some(command::Kind::GoNativeInput(go)) => go
                .input
                .as_ref()
                .map(|input| {
                    input
                        .content
                        .iter()
                        .map(|block| match &block.block {
                            Some(content_block::Block::Text(text)) => text.text.len(),
                            Some(content_block::Block::Attachment(_)) | None => 0,
                        })
                        .sum()
                })
                .unwrap_or(0),
            Some(command::Kind::GoNativeSteer(go)) => go
                .steer
                .as_ref()
                .map(|steer| {
                    steer
                        .content
                        .iter()
                        .map(|block| match &block.block {
                            Some(content_block::Block::Text(text)) => text.text.len(),
                            Some(content_block::Block::Attachment(_)) | None => 0,
                        })
                        .sum()
                })
                .unwrap_or(0),
            _ => 0,
        };
        f.debug_struct("Deliver")
            .field(
                "command_bytes",
                &self.command.as_ref().map(Message::encoded_len).unwrap_or(0),
            )
            .field("text_bytes", &text_bytes)
            .finish()
    }
}

impl fmt::Debug for crate::worker::ipc::Attach {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Attach")
            .field("protocol_version", &self.protocol_version)
            .field("execution_id", &self.execution_id)
            .field("generation", &self.generation)
            .field("secret_bytes", &self.secret.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::ipc::Ownership {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ownership")
            .field("execution_id", &self.execution_id)
            .field("generation", &self.generation)
            .field("phase", &self.phase)
            .field("secret_sha256_bytes", &self.secret_sha256.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::AttachmentRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentRef")
            .field("size", &self.size)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::AttachmentChunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentChunk")
            .field("data_bytes", &self.data.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::ipc::LocalFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalFile")
            .field("size", &self.size)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::BlockStarted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockStarted")
            .field("block_id", &self.block_id)
            .field("rev", &self.rev)
            .field("agent_bytes", &self.agent.len())
            .field("model_bytes", &self.model.len())
            .field("tool_name_bytes", &self.tool_name.len())
            .field("summary_bytes", &self.summary.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::PhaseChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PhaseChanged")
            .field("execution_id", &self.execution_id)
            .field("phase", &self.phase)
            .field("tool_name_bytes", &self.tool_name.len())
            .field("summary_bytes", &self.summary.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::MediaChunk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaChunk")
            .field("part", &self.part)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::media_chunk::Part {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Header(header) => f
                .debug_struct("Header")
                .field("media_id", &header.media_id)
                .field("size", &header.size)
                .finish_non_exhaustive(),
            Self::Data(data) => f
                .debug_struct("Data")
                .field("data_bytes", &data.len())
                .finish(),
        }
    }
}

impl fmt::Debug for crate::worker::v1::DeliverDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeliverDecision")
            .field("request_id", &self.request_id)
            .field("decision_id", &self.decision_id)
            .field("generation", &self.generation)
            .field("kind", &self.kind)
            .field("decision_payload_json", &"[REDACTED]")
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::RequestOpened {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestOpened")
            .field("request_id", &self.request_id)
            .field("execution_id", &self.execution_id)
            .field("generation", &self.generation)
            .field("kind", &self.kind)
            .field("payload_json", &"[REDACTED]")
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::TodoItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TodoItem")
            .field("text_bytes", &self.text.len())
            .field("status", &self.status)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::TodoUpdated {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TodoUpdated")
            .field("execution_id", &self.execution_id)
            .field("generation", &self.generation)
            .field("revision", &self.revision)
            .field("lane_block_id", &self.lane_block_id)
            .field("items", &self.items.len())
            .field("omitted", &self.omitted)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::PromptSuggested {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PromptSuggested")
            .field("execution_id", &self.execution_id)
            .field("generation", &self.generation)
            .field("input_command_id", &self.input_command_id)
            .field("text_bytes", &self.text.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::BackgroundTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackgroundTask")
            .field("task_id", &self.task_id)
            .field("kind", &self.kind)
            .field("block_id", &self.block_id)
            .field("description_bytes", &self.description.len())
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for crate::worker::v1::DecisionApplied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecisionApplied")
            .field("request_id", &self.request_id)
            .field("decision_id", &self.decision_id)
            .field("proof_kind", &self.proof_kind)
            .field("proof_payload_json", &"[REDACTED]")
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::Instructions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Instructions")
            .field("mode", &self.mode)
            .field("preset_id", &self.preset_id)
            .field("revision", &self.revision)
            .field("title_bytes", &self.title.len())
            .field("text_bytes", &self.text.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::AgentCallRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentCallRequest")
            .field("execution_id", &self.execution_id)
            .field("generation", &self.generation)
            .field("call_id", &self.call_id)
            .field("tool", &self.tool)
            .field("arguments_bytes", &self.arguments_json.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::AgentCallResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentCallResponse")
            .field("result_bytes", &self.result_json.len())
            .field("error_code", &self.error_code)
            .field("error_message_bytes", &self.error_message.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::ipc::AgentCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentCall")
            .field("call_id", &self.call_id)
            .field("tool", &self.tool)
            .field("arguments_bytes", &self.arguments_json.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::ipc::AgentCallResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentCallResult")
            .field("call_id", &self.call_id)
            .field("result_bytes", &self.result_json.len())
            .field("error_code", &self.error_code)
            .finish_non_exhaustive()
    }
}

/// Значение секрета — данные одного сообщения: в `Debug` его нет, только размер.
impl fmt::Debug for crate::worker::v1::SecretDeliver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretDeliver")
            .field("request_id", &self.request_id)
            .field("conversation_id", &self.conversation_id)
            .field("generation", &self.generation)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("value_bytes", &self.value.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::RevokeSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RevokeSecret")
            .field("request_id", &self.request_id)
            .field("conversation_id", &self.conversation_id)
            .field("up_to", &self.up_to)
            .field("reason", &self.reason)
            .field("max_expires_at_ms", &self.max_expires_at_ms)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::SecretDelivered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretDelivered")
            .field("request_id", &self.request_id)
            .field("conversation_id", &self.conversation_id)
            .field("generation", &self.generation)
            .field("path_bytes", &self.path.len())
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::SecretFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretFailed")
            .field("request_id", &self.request_id)
            .field("conversation_id", &self.conversation_id)
            .field("generation", &self.generation)
            .field("reason", &self.reason)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::SecretRemoved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretRemoved")
            .field("request_id", &self.request_id)
            .field("conversation_id", &self.conversation_id)
            .field("cap", &self.cap)
            .field("reason", &self.reason)
            .finish()
    }
}

// Описание задачи владельца несёт его команду и окружение: в логи идёт только размер.
impl fmt::Debug for crate::worker::v1::OwnerJobSubmit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnerJobSubmit")
            .field("request_id", &self.request_id)
            .field("spec_bytes", &self.spec_json.len())
            .finish()
    }
}

// Хвост вывода — данные владельца: в логи идёт только размер.
impl fmt::Debug for crate::worker::v1::OwnerJobFinished {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OwnerJobFinished")
            .field("job_id", &self.job_id)
            .field("state", &self.state)
            .field("exit_code", &self.exit_code)
            .field("tail_bytes", &self.tail.len())
            .field("outputs_dir", &self.outputs_dir)
            .field("outputs_note", &self.outputs_note)
            .finish()
    }
}

/// Токен раннера — данные одного сообщения: в `Debug` его нет, только размер.
impl fmt::Debug for crate::worker::v1::RunnerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunnerToken")
            .field("machine_id", &self.machine_id)
            .field("installation_id", &self.installation_id)
            .field("restore_generation", &self.restore_generation)
            .field("token_bytes", &self.token.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::SecretRemoveFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretRemoveFailed")
            .field("request_id", &self.request_id)
            .field("conversation_id", &self.conversation_id)
            .field("cap", &self.cap)
            .field("reason", &self.reason)
            .finish()
    }
}

/// Код привязки одноразовый, но живёт 15 минут: в `Debug` только его длина.
impl fmt::Debug for crate::enroll::v1::JoinRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinRequest")
            .field("code_bytes", &self.code.len())
            .field("hostname", &self.hostname)
            .field("worker_version", &self.worker_version)
            .finish()
    }
}

impl fmt::Debug for crate::enroll::v1::JoinResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JoinResponse")
            .field("machine_id", &self.machine_id)
            .field("installation_id", &self.installation_id)
            .field("restore_generation", &self.restore_generation)
            .field("token_bytes", &self.token.len())
            .field("ca_der_bytes", &self.ca_der.len())
            .field("grpc_endpoint", &self.grpc_endpoint)
            .finish()
    }
}

// Идентификаторы привязки и имена навыков — данные одного запроса: в логи идёт
// только форма запроса и размеры, ни самих id, ни имён.
impl fmt::Debug for crate::worker::v1::RequestSessionCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestSessionCatalog")
            .field("request_id_bytes", &self.request_id.len())
            .field("conversation_id_bytes", &self.conversation_id.len())
            .field("execution_id_bytes", &self.execution_id.len())
            .field("execution_generation", &self.execution_generation)
            .field("harness_bytes", &self.harness.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::SessionCatalogEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionCatalogEntry")
            .field("selection_id_bytes", &self.selection_id.len())
            .field("kind", &self.kind)
            .field("name_bytes", &self.name.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::SessionCatalogReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionCatalogReply")
            .field("request", &self.request)
            .field("status", &self.status)
            .field("snapshot_id_bytes", &self.snapshot_id.len())
            .field("entries", &self.entries.len())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::McpSecretPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpSecretPair")
            .field("key", &self.key)
            .field("value_bytes", &self.value.len())
            .field("keep", &self.keep)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::McpConfigRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpConfigRequest")
            .field("request_id", &self.request_id)
            .field("harness", &self.harness)
            .field("action", &self.action)
            .field("name", &self.name)
            .field("digest", &self.digest)
            .field("transport", &self.transport)
            .field("command_items", &self.command.len())
            .field("url_bytes", &self.url.len())
            .field(
                "env_keys",
                &self.env.iter().map(|p| &p.key).collect::<Vec<_>>(),
            )
            .field(
                "header_keys",
                &self.headers.iter().map(|p| &p.key).collect::<Vec<_>>(),
            )
            .field("enabled", &self.enabled)
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GoNativeInputProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoNativeInputProbe")
            .field("dispatch_attempt", &self.dispatch_attempt)
            .field("execution_generation", &self.execution_generation)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for crate::worker::v1::GoNativeInputReadinessReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoNativeInputReadinessReply")
            .field("correlation_present", &self.correlation.is_some())
            .field("status", &self.status)
            .field("offer_present", &!self.offer_id.is_empty())
            .finish()
    }
}

impl fmt::Debug for crate::worker::v1::GoNativeInputDelivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoNativeInputDelivery")
            .field("correlation_present", &self.correlation.is_some())
            .field("offer_present", &!self.offer_id.is_empty())
            .field("command_present", &self.command.is_some())
            .finish()
    }
}

impl fmt::Debug for crate::worker::ipc::GoNativeInputDelivery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoNativeInputDelivery")
            .field("correlation_present", &self.correlation.is_some())
            .field("offer_present", &!self.offer_id.is_empty())
            .field("delivery_present", &self.delivery.is_some())
            .finish()
    }
}

// Даже вложенные сообщения сверки не раскрывают UUID, курсоры и отпечатки.
macro_rules! redacted_observation {
    ($module:ident, $name:ident) => {
        impl fmt::Debug for crate::worker::$module::$name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct(stringify!($name)).finish_non_exhaustive()
            }
        }
    };
}

redacted_observation!(v1, GoNativeInputObservation);
redacted_observation!(v1, GoNativeInputSjEvidence);
redacted_observation!(v1, GoNativeInputReconcileRequest);
redacted_observation!(v1, GoNativeInputReconcileReply);
redacted_observation!(ipc, GoNativeInputReconcileRequest);
redacted_observation!(ipc, GoNativeInputReconcileReply);
