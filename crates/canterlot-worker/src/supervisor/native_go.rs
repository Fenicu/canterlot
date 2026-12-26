use super::{Lifecycle, Supervisor, SupervisorError, Uuid, up};
use canterlot_proto::{
    go_native_execution as native,
    worker::{
        ipc::{self, DeliverAck},
        v1::{Command, CompactionState, GoNativeExecutionBinding, command::Kind},
    },
};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::Path, sync::Arc};

use crate::{
    config::{SecretConfig, WorkerConfig},
    go_execution::acquire_local_native_execution_profile,
};

#[derive(Default)]
pub(super) struct NativeGo {
    pub(super) selected: bool,
    pub(super) effective: Option<GoNativeExecutionBinding>,
    pub(super) switching: Option<(Uuid, u32)>,
    pub(super) config: Option<Arc<WorkerConfig>>,
    // Очередь может очистить текст и пути до переподключения; сравниваем
    // полный исходный конверт, включая попытку и представление вложений.
    frames: HashMap<Uuid, [u8; 32]>,
}

impl NativeGo {
    pub(super) fn has_frame(&self, command: Uuid) -> bool {
        self.frames.contains_key(&command)
    }
}

fn fingerprint(frame: &impl prost::Message) -> [u8; 32] {
    Sha256::digest(frame.encode_to_vec()).into()
}

impl Supervisor {
    pub(super) fn native_only(&self) -> bool {
        self.spec.native_go.is_some() || self.native_go.selected
    }

    fn select_native(&mut self) -> bool {
        if !self.release.go_native_execution() || self.named_only || self.go_start_binding.is_some()
        {
            return false;
        }
        if !self.native_only() && (self.start_attempted || self.started.is_some()) {
            return false;
        }
        self.native_go.selected = true;
        self.spec.native_go.is_some()
    }

    fn native_command_id(&self, command: &Command) -> Option<Uuid> {
        (command.execution_id == self.spec.execution_id.to_string()
            && command.execution_generation == self.spec.generation)
            .then(|| Uuid::parse_str(&command.command_id).ok())
            .flatten()
    }

    pub(super) fn native_config(&self) -> Option<Arc<WorkerConfig>> {
        let spec = self.spec.native_go.as_ref()?;
        let data_dir = crate::go_execution::data_dir_from_exec_dir(&self.exec_dir).ok()?;
        // Адаптеры принимают WorkerConfig; передаём им только используемые
        // закрепления и локально выведенный каталог, без параметров хаба.
        Some(Arc::new(WorkerConfig {
            machine_id: spec.machine_id,
            restore_generation: spec.restore_generation,
            data_dir,
            go_profiles: spec.go_profiles.clone(),
            hub_url: String::new(),
            hub_dial: None,
            ca_cert: Default::default(),
            token_file: Default::default(),
            installation_id: Uuid::nil(),
            timers: Default::default(),
            execution: Default::default(),
            machine: Default::default(),
            attachments: Default::default(),
            claude_code: None,
            codex: None,
            opencode: None,
            pi: None,
            legacy_ignored: None,
            // Адаптеры не используют службу секретов воркера. Закрепляем путь
            // за исполнением, чтобы конфиг не ссылался на общий каталог XDG.
            secrets: SecretConfig {
                base_dir: Some(self.exec_dir.join("unused-secrets")),
            },
            memory: Default::default(),
            jobs: Default::default(),
            runners: Default::default(),
            shutdown_inhibit: false,
            container: Default::default(),
        }))
    }

    pub(super) async fn recheck_native_binding(
        config: Arc<WorkerConfig>,
        binding: &GoNativeExecutionBinding,
    ) -> Result<(), &'static str> {
        let binding = binding.clone();
        tokio::task::spawn_blocking(move || {
            acquire_local_native_execution_profile(&config, &binding)
                .map(drop)
                .map_err(|error| error.code())
        })
        .await
        .map_err(|_| "local_native_identity_unavailable")?
    }

    pub(super) async fn on_native_start(
        &mut self,
        frame: ipc::GoNativeStart,
    ) -> Result<(), SupervisorError> {
        if !self.select_native() || !native::valid_ipc_start(&frame) {
            return Ok(());
        }
        let (Some(binding), Some(command), Some(start)) =
            (&frame.binding, &frame.command, &frame.start)
        else {
            return Ok(());
        };
        let Some(id) = self.native_command_id(command) else {
            return Ok(());
        };
        let Some(Kind::GoNativeStart(operation)) = &command.kind else {
            return Ok(());
        };
        if !operation
            .start
            .as_ref()
            .is_some_and(|start| start.conversation_id == self.spec.conversation_id.to_string())
        {
            return Ok(());
        }
        let digest = fingerprint(&frame);
        if self.native_go.frames.get(&id) == Some(&digest) {
            if let Some(started) = self.started.clone() {
                self.send(up::Msg::CliStarted(started));
            }
            return Ok(());
        }
        if self.start_attempted || !matches!(self.lifecycle, Lifecycle::Starting) {
            return Ok(());
        }
        let Some(config) = self.native_config() else {
            return Ok(());
        };
        if binding.target_machine_id != config.machine_id.to_string()
            || binding.restore_generation != config.restore_generation.to_string()
        {
            return Ok(());
        }
        self.native_go.frames.insert(id, digest);
        self.native_go.config = Some(config);
        self.native_go.effective = Some(binding.clone());
        self.start_cli_impl(start.clone(), None).await
    }

    pub(super) async fn on_native_deliver(
        &mut self,
        frame: ipc::GoNativeDeliver,
    ) -> Result<(), SupervisorError> {
        let valid = self.select_native() && native::valid_ipc_deliver(&frame);
        let Some(deliver) = &frame.deliver else {
            return Ok(());
        };
        let Some(command) = &deliver.command else {
            return Ok(());
        };
        let ack = |result: &str| {
            up::Msg::DeliverAck(DeliverAck {
                command_id: command.command_id.clone(),
                dispatch_attempt: command.dispatch_attempt,
                result: result.into(),
            })
        };
        let (Some(binding), Some(effective), Some(config), Some(id)) = (
            &frame.binding,
            self.native_go.effective.clone(),
            self.native_go.config.clone(),
            self.native_command_id(command),
        ) else {
            self.send(ack("invalid"));
            return Ok(());
        };
        if !valid || !native::same_native_execution_identity(&effective, binding) {
            self.send(ack("invalid"));
            return Ok(());
        }
        let (conversation, blocks, steer, settings_model) = match &command.kind {
            Some(Kind::GoNativeInput(go)) => {
                let input = go.input.as_ref().unwrap();
                (
                    &input.conversation_id,
                    &input.content,
                    false,
                    input
                        .settings
                        .as_ref()
                        .map(|settings| settings.model.as_str()),
                )
            }
            Some(Kind::GoNativeSteer(go)) => {
                let steer = go.steer.as_ref().unwrap();
                let changes = steer.settings.as_ref().is_some_and(|settings| {
                    !settings.model.is_empty()
                        || !settings.effort.is_empty()
                        || !settings.permission_mode.is_empty()
                        || settings.instructions.is_some()
                });
                if changes {
                    self.send(ack("invalid"));
                    return Ok(());
                }
                (&steer.conversation_id, &steer.content, true, None)
            }
            _ => return Ok(()),
        };
        if *conversation != self.spec.conversation_id.to_string() {
            self.send(ack("invalid"));
            return Ok(());
        }
        let digest = fingerprint(&frame);
        if let Some(previous) = self.native_go.frames.get(&id) {
            self.send(ack(if *previous != digest {
                "invalid"
            } else if steer {
                "steer_duplicate"
            } else {
                "duplicate"
            }));
            return Ok(());
        }
        match self.lifecycle {
            Lifecycle::Draining { .. } => {
                self.send(ack("execution_closed"));
                return Ok(());
            }
            Lifecycle::Stopping(_) => {
                self.send(ack("execution_stopped"));
                return Ok(());
            }
            Lifecycle::Starting => {
                self.send(ack("invalid"));
                return Ok(());
            }
            Lifecycle::Running => {}
        }
        let switching = self.native_go.switching;
        let allowed = if steer {
            switching.is_none() && native::valid_native_fixed_operation(&effective, binding)
        } else {
            native::valid_native_input_switch(&effective, binding, settings_model)
                || switching
                    .and_then(|key| self.inputs.get(&key))
                    .and_then(|input| input.native_binding.as_ref())
                    .is_some_and(|pending| {
                        native::valid_native_input_switch(pending, binding, settings_model)
                    })
        };
        if !allowed
            || super::input_settings(command).is_err()
            || !local_files_match(&self.exec_dir, &deliver.files, blocks).await
        {
            self.send(ack("invalid"));
            return Ok(());
        }
        if self.inputs.contains_key(&(id, command.dispatch_attempt))
            || self.transmitted.contains(&id)
        {
            self.send(ack("invalid"));
            return Ok(());
        }
        self.native_go.frames.insert(id, digest);
        if let Err(reason) = Self::recheck_native_binding(config, binding).await {
            self.reject_native_input((id, command.dispatch_attempt), reason)?;
            self.send(ack(if steer { "steer_rejected" } else { "rejected" }));
            return Ok(());
        }
        let deliver = frame.deliver.unwrap();
        let command = deliver.command.unwrap();
        if steer {
            self.on_steer_command(command, deliver.files).await
        } else {
            self.accept_deliver_command(command, deliver.files);
            Ok(())
        }
    }

    pub(super) async fn on_native_compact(
        &mut self,
        frame: ipc::GoNativeCompact,
    ) -> Result<(), SupervisorError> {
        if !self.select_native() || !native::valid_ipc_compact(&frame) {
            return Ok(());
        }
        let (Some(binding), Some(command), Some(effective), Some(config)) = (
            &frame.binding,
            &frame.command,
            &self.native_go.effective,
            self.native_go.config.clone(),
        ) else {
            return Ok(());
        };
        let Some(id) = self.native_command_id(command) else {
            return Ok(());
        };
        if !native::same_native_execution_identity(effective, binding)
            || self.native_go.frames.contains_key(&id)
            || matches!(
                self.lifecycle,
                Lifecycle::Starting | Lifecycle::Draining { .. }
            )
        {
            return Ok(());
        }
        self.native_go.frames.insert(id, fingerprint(&frame));
        let attempt = command.dispatch_attempt;
        if self.native_go.switching.is_some()
            || !native::valid_native_fixed_operation(effective, binding)
            || Self::recheck_native_binding(config, binding).await.is_err()
        {
            return self.compaction_record(
                &command.command_id,
                attempt,
                CompactionState::RejectedStale,
            );
        }
        if self.pending_compaction.is_some() || self.compaction_episode.is_some() {
            return self.compaction_record(
                &command.command_id,
                attempt,
                CompactionState::NotApplicable,
            );
        }
        self.on_compact(command.command_id.clone(), attempt).await
    }
}

async fn local_files_match(
    exec_dir: &Path,
    files: &[ipc::LocalFile],
    blocks: &[canterlot_proto::worker::v1::ContentBlock],
) -> bool {
    use canterlot_proto::worker::v1::content_block::Block;

    if files.is_empty() {
        return true;
    }
    let Ok(directory) = tokio::fs::canonicalize(exec_dir.join("attachments")).await else {
        return false;
    };
    let Ok(execution) = tokio::fs::canonicalize(exec_dir).await else {
        return false;
    };
    if directory != execution.join("attachments") {
        return false;
    }
    let refs = blocks.iter().filter_map(|block| match &block.block {
        Some(Block::Attachment(reference)) => Some(reference),
        _ => None,
    });
    for (file, reference) in files.iter().zip(refs) {
        let Ok(id) = Uuid::parse_str(&reference.attachment_id) else {
            return false;
        };
        let expected = directory.join(crate::attachments::safe_file_name(id, &reference.name));
        if Path::new(&file.path) != expected
            || !tokio::fs::symlink_metadata(expected)
                .await
                .is_ok_and(|meta| meta.is_file() && meta.len() == reference.size)
        {
            return false;
        }
    }
    true
}
