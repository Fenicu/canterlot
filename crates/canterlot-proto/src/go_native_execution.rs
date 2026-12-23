//! Структурная проверка нативных команд и конвертов Go.
//!
//! Здесь только форма и согласование возможности: права на оплату, владение
//! исполнением, повтор и допуск к запуску проверяются отдельными границами.
//! Привязка не несёт путей, окружения и секретов, а обёрнутые данные обязаны
//! укладываться в те же пределы, что и обычные команды.

use crate::go_declarations::{canonical_uuid, valid_launch_model};
use crate::limits::{
    IPC_MAX_MESSAGE_BYTES, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_NAME_BYTES,
    MAX_ATTACHMENTS_PER_INPUT, MAX_INPUT_TEXT_BYTES, MAX_PRESET_TEXT_BYTES, MAX_WORKDIR_BYTES,
    check_deliver_input, check_ipc_message, valid_account,
};
use crate::release::ReleaseGates;
use crate::worker::ipc;
use prost::Message;

use crate::worker::v1::{
    AttachmentRef, Command, ContentBlock, GoNativeCompact, GoNativeExecutionBinding, GoNativeInput,
    GoNativeStart, GoNativeSteer, GoPricing, SettingsOverride, command, content_block,
};

/// Независимая возможность нативных команд Go на обоих каналах.
pub const CAPABILITY_GO_NATIVE_EXECUTION_V1: &str = "go_native_execution_v1";

/// Хаб подтверждает нативную возможность только при собственной поддержке и
/// явном предложении воркера; старое предложение без поддержки хаба не проходит.
pub fn hub_accepts_offer(hub_supported: bool, worker_offered: bool) -> bool {
    hub_supported && worker_offered
}

/// Канал «воркер — хаб»: мало открытого рубильника, нужно ещё положительное
/// предложение воркера и согласие хаба именно этой возможностью на текущем
/// соединении. Прежние возможности Go её не подразумевают.
pub fn hub_worker_capability(
    release: ReleaseGates,
    offered: bool,
    accepted_capabilities: &[String],
) -> bool {
    release.go_native_execution()
        && offered
        && accepted_capabilities
            .iter()
            .any(|capability| capability == CAPABILITY_GO_NATIVE_EXECUTION_V1)
}

/// Канал «воркер — сопровождение»: отдельная проверка списка возможностей
/// текущего прикреплённого сопровождения, независимая от связи с хабом.
pub fn worker_supervisor_capability(
    release: ReleaseGates,
    attached_ipc_capabilities: &[String],
) -> bool {
    release.go_native_execution()
        && attached_ipc_capabilities
            .iter()
            .any(|capability| capability == CAPABILITY_GO_NATIVE_EXECUTION_V1)
}

/// Оба канала нужны раздельно: поддержка одного не заменяет другой.
pub fn execution_capability(
    release: ReleaseGates,
    offered: bool,
    accepted_capabilities: &[String],
    attached_ipc_capabilities: &[String],
) -> bool {
    hub_worker_capability(release, offered, accepted_capabilities)
        && worker_supervisor_capability(release, attached_ipc_capabilities)
}

/// Строки, которые прежние возможности Go не делают нативной возможностью.
pub const PRIOR_GO_CAPABILITIES: &[&str] = &[
    "go_execution_v1",
    "go_native_catalog_v1",
    "go_declarations_v1",
    "compact_v1",
    "steer_v1",
];

pub fn is_native_command(command: &Command) -> bool {
    matches!(
        command.kind,
        Some(
            command::Kind::GoNativeStart(_)
                | command::Kind::GoNativeInput(_)
                | command::Kind::GoNativeSteer(_)
                | command::Kind::GoNativeCompact(_)
        )
    )
}

/// Нормализованное имя вложения — уже базовое имя без разделителей пути:
/// оно не должно скрывать обход каталога или длинную приставку до слэша.
fn valid_attachment_name(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_ATTACHMENT_NAME_BYTES
        && raw != "."
        && raw != ".."
        && !raw
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\'))
}

fn valid_opencode_session_id(native: &str) -> bool {
    native.strip_prefix("ses_").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= 200
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    })
}

/// Нативный ID Pi — абсолютный путь файла сессии вида
/// `<время>_<id>.jsonl`, без обхода каталога и управляющих символов. Файл
/// здесь не открывается: проверка только структурная.
fn valid_pi_session_path(native: &str) -> bool {
    if native.is_empty()
        || native.len() > MAX_WORKDIR_BYTES
        || !native.starts_with('/')
        || native.contains('\0')
        || native.contains('\\')
        || native.chars().any(char::is_control)
    {
        return false;
    }
    let mut last = None;
    for part in native[1..].split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return false;
        }
        last = Some(part);
    }
    let Some(name) = last else {
        return false;
    };
    if name.len() > MAX_ATTACHMENT_NAME_BYTES {
        return false;
    }
    let Some(stem) = name.strip_suffix(".jsonl") else {
        return false;
    };
    let Some((_, id)) = stem.rsplit_once('_') else {
        return false;
    };
    !id.is_empty()
}

fn valid_native_resume_id(harness: &str, native: &str) -> bool {
    match harness {
        "opencode" => valid_opencode_session_id(native),
        "pi" => valid_pi_session_path(native),
        _ => false,
    }
}

fn varint_len(mut value: u64) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

/// Длина внешнего `ControlToSupervisor` с одним length-delimited полем:
/// ключ oneof-варианта, длина вложенного сообщения и само сообщение. Нужна,
/// чтобы предел IPC считался по точному кадру без клонирования большого тела.
fn outer_ipc_len<M: Message>(tag: u32, value: &M) -> usize {
    let inner = value.encoded_len();
    let key = (u64::from(tag) << 3) | 2;
    varint_len(key) + varint_len(inner as u64) + inner
}

fn outer_ipc_fits<M: Message>(tag: u32, value: &M) -> bool {
    outer_ipc_len(tag, value) <= IPC_MAX_MESSAGE_BYTES
}

/// Тип без параметров, нормализованный в нижний регистр, из символов токена RFC 6838.
fn valid_mime(raw: &str) -> bool {
    let token = |part: &str| {
        !part.is_empty()
            && part.len() <= 63
            && part.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"!#$&^_.+-".contains(&byte)
            })
    };
    match raw.split_once('/') {
        Some((kind, subtype)) => token(kind) && token(subtype),
        None => false,
    }
}

fn valid_attachment(reference: &AttachmentRef) -> bool {
    canonical_uuid(&reference.attachment_id)
        && valid_attachment_name(&reference.name)
        && valid_mime(&reference.mime)
        && reference.size <= MAX_ATTACHMENT_BYTES
        && reference.sha256.len() == 64
        && reference
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_content(content: &[ContentBlock]) -> bool {
    let mut attachments = 0usize;
    let mut text_bytes = 0usize;
    for block in content {
        match &block.block {
            Some(content_block::Block::Text(text)) => {
                text_bytes = text_bytes.saturating_add(text.text.len());
            }
            Some(content_block::Block::Attachment(reference)) => {
                attachments += 1;
                if attachments > MAX_ATTACHMENTS_PER_INPUT || !valid_attachment(reference) {
                    return false;
                }
            }
            None => return false,
        }
    }
    text_bytes <= MAX_INPUT_TEXT_BYTES
}

fn valid_settings(settings: Option<&SettingsOverride>, effective_model: &str) -> bool {
    settings.is_none_or(|settings| {
        (settings.model.is_empty() || settings.model == effective_model)
            && settings
                .instructions
                .as_ref()
                .is_none_or(|instructions| instructions.text.len() <= MAX_PRESET_TEXT_BYTES)
    })
}

/// Полная структурная проверка 14-полевой привязки: канонические ID, закрытый
/// харнесс, имена учётной записи и профиля, положительные ревизии и поколения,
/// действующая модель `opencode-go/...`, известная цена.
pub fn valid_binding(binding: &GoNativeExecutionBinding) -> bool {
    valid_account(&binding.profile_name)
        && matches!(binding.harness.as_str(), "pi" | "opencode")
        && canonical_uuid(&binding.native_profile_id)
        && canonical_uuid(&binding.native_revision)
        && valid_account(&binding.usage_source)
        && canonical_uuid(&binding.source_profile_id)
        && canonical_uuid(&binding.source_binding_revision)
        && binding.account_revision > 0
        && binding.pair_generation > 0
        && canonical_uuid(&binding.approval_request_id)
        && canonical_uuid(&binding.restore_generation)
        && canonical_uuid(&binding.target_machine_id)
        && valid_launch_model(&binding.model)
        && matches!(
            GoPricing::try_from(binding.pricing),
            Ok(GoPricing::Free | GoPricing::Paid)
        )
}

pub fn valid_start(value: &GoNativeStart) -> bool {
    let (Some(binding), Some(start)) = (&value.binding, &value.start) else {
        return false;
    };
    valid_binding(binding)
        && start.harness == binding.harness
        && start.model == binding.model
        && canonical_uuid(&start.conversation_id)
        && (start.native_conversation_id.is_empty()
            || valid_native_resume_id(&binding.harness, &start.native_conversation_id))
        && start.worktree.is_none()
        && start.workdir.len() <= MAX_WORKDIR_BYTES
        && !start.workdir.contains('\0')
        && start
            .instructions
            .as_ref()
            .is_none_or(|instructions| instructions.text.len() <= MAX_PRESET_TEXT_BYTES)
}

pub fn valid_input(value: &GoNativeInput) -> bool {
    let (Some(binding), Some(input)) = (&value.binding, &value.input) else {
        return false;
    };
    valid_binding(binding)
        && canonical_uuid(&input.input_id)
        && canonical_uuid(&input.conversation_id)
        && valid_content(&input.content)
        && valid_settings(input.settings.as_ref(), &binding.model)
}

pub fn valid_steer(value: &GoNativeSteer) -> bool {
    let (Some(binding), Some(steer)) = (&value.binding, &value.steer) else {
        return false;
    };
    valid_binding(binding)
        && canonical_uuid(&steer.input_id)
        && canonical_uuid(&steer.conversation_id)
        && canonical_uuid(&steer.expected_running_command_id)
        && valid_content(&steer.content)
        && valid_settings(steer.settings.as_ref(), &binding.model)
}

pub fn valid_compact(value: &GoNativeCompact) -> bool {
    let (Some(binding), Some(_)) = (&value.binding, &value.compact) else {
        return false;
    };
    valid_binding(binding)
}

/// Проверка целой нативной команды: личность команды, попытка, поколение
/// исполнения, вид и целостность обёрнутого тела вместе с пределами всей
/// команды (включая привязку и обёртку).
pub fn valid_command(command: &Command) -> bool {
    if !canonical_uuid(&command.command_id)
        || !canonical_uuid(&command.execution_id)
        || command.dispatch_attempt == 0
        || i32::try_from(command.dispatch_attempt).is_err()
        || command.execution_generation == 0
    {
        return false;
    }
    let valid = match &command.kind {
        Some(command::Kind::GoNativeStart(value)) => valid_start(value),
        Some(command::Kind::GoNativeInput(value)) => valid_input(value),
        Some(command::Kind::GoNativeSteer(value)) => valid_steer(value),
        Some(command::Kind::GoNativeCompact(value)) => valid_compact(value),
        _ => false,
    };
    valid && check_deliver_input(command).is_ok()
}

fn valid_local_file(file: &ipc::LocalFile, reference: &AttachmentRef) -> bool {
    !file.path.is_empty()
        && file.path.len() <= MAX_WORKDIR_BYTES
        && !file.path.contains('\0')
        && valid_attachment_name(&file.name)
        && valid_mime(&file.mime)
        && file.size <= MAX_ATTACHMENT_BYTES
        && file.name == reference.name
        && file.mime == reference.mime
        && file.size == reference.size
        && file.image == reference.image
}

fn attachment_refs(command: &Command) -> Vec<&AttachmentRef> {
    let content: &[ContentBlock] = match &command.kind {
        Some(command::Kind::GoNativeInput(value)) => value
            .input
            .as_ref()
            .map(|input| input.content.as_slice())
            .unwrap_or_default(),
        Some(command::Kind::GoNativeSteer(value)) => value
            .steer
            .as_ref()
            .map(|steer| steer.content.as_slice())
            .unwrap_or_default(),
        _ => &[],
    };
    content
        .iter()
        .filter_map(|block| match &block.block {
            Some(content_block::Block::Attachment(reference)) => Some(reference),
            _ => None,
        })
        .collect()
}

fn has_capability(capabilities: &[String], wanted: &str) -> bool {
    capabilities.iter().any(|capability| capability == wanted)
}

fn start_cli_projection_matches(
    cli: &ipc::StartCli,
    start: &crate::worker::v1::StartExecution,
) -> bool {
    let capabilities = &start.capabilities;
    let has = |wanted: &str| has_capability(capabilities, wanted);
    let expected_prompt_suggestions =
        start.prompt_suggestions && !start.isolate_mcp && has("prompt_suggestions_v1");
    let expected_inline_revision = if start.inline_suggestion_revision > 0
        && !start.isolate_mcp
        && start.canterlot_mcp != "side"
        && has("inline_next_v1")
    {
        start.inline_suggestion_revision
    } else {
        0
    };
    let expected_multiple_choice = start.multiple_choice_root
        && start.harness == "codex"
        && !start.isolate_mcp
        && start.canterlot_mcp != "side"
        && start.fork_from_native.is_empty()
        && start.fork_recipe.is_none()
        && has("codex_multiple_choice_v1");
    cli.profile == start.harness
        && cli.workdir == start.workdir
        && cli.native_conversation_id == start.native_conversation_id
        && cli.model == start.model
        && cli.effort == start.effort
        && cli.permission_mode == start.permission_mode
        && cli.instructions == start.instructions
        && cli.isolate_mcp == start.isolate_mcp
        && cli.fork_from_native == start.fork_from_native
        && cli.canterlot_mcp == start.canterlot_mcp
        && cli.disable_claude_auto_memory == start.disable_claude_auto_memory
        && cli.fork_recipe == start.fork_recipe
        && cli.fork_at_v1 == start.fork_at
        && cli.source_workdir.is_empty()
        && cli.pilot_v1 == has("pilot_v1")
        && cli.todo_v1 == has("todo_v1")
        && cli.compact_v1 == has("compact_v1")
        && cli.background_v1 == has("background_v1")
        && cli.session_tools_v1 == has("session_tools_v1")
        && cli.mcp_servers_v1 == has("mcp_servers_v1")
        && cli.send_now_v1 == has("send_now_v1")
        && cli.prompt_suggestions == expected_prompt_suggestions
        && cli.inline_suggestion_revision == expected_inline_revision
        && cli.multiple_choice_root == expected_multiple_choice
}

/// Конверт сопровождения для нативного запуска: та же привязка в обёртке и
/// исходной команде, целая команда и проекция `StartCli` без расхождений со
/// StartExecution, предел всего IPC-конверта.
pub fn valid_ipc_start(value: &ipc::GoNativeStart) -> bool {
    if check_ipc_message(value).is_err() || !outer_ipc_fits(24, value) {
        return false;
    }
    let (Some(binding), Some(cli), Some(command)) = (&value.binding, &value.start, &value.command)
    else {
        return false;
    };
    if !valid_binding(binding) || !valid_command(command) {
        return false;
    }
    let Some(command::Kind::GoNativeStart(operation)) = &command.kind else {
        return false;
    };
    if operation.binding.as_ref() != Some(binding) {
        return false;
    }
    let Some(start) = operation.start.as_ref() else {
        return false;
    };
    start_cli_projection_matches(cli, start) && cli.profile == binding.harness
}

/// Конверт доставки: исходная команда ввода или вливания с той же привязкой,
/// допустимые локальные файлы ровно для вложенных вложений и общий предел IPC.
pub fn valid_ipc_deliver(value: &ipc::GoNativeDeliver) -> bool {
    if check_ipc_message(value).is_err() || !outer_ipc_fits(25, value) {
        return false;
    }
    let (Some(binding), Some(deliver)) = (&value.binding, &value.deliver) else {
        return false;
    };
    if !valid_binding(binding) {
        return false;
    }
    let Some(command) = &deliver.command else {
        return false;
    };
    if !valid_command(command) {
        return false;
    }
    let operation_binding = match &command.kind {
        Some(command::Kind::GoNativeInput(value)) => value.binding.as_ref(),
        Some(command::Kind::GoNativeSteer(value)) => value.binding.as_ref(),
        _ => return false,
    };
    if operation_binding != Some(binding) {
        return false;
    }
    let references = attachment_refs(command);
    if deliver.files.len() != references.len() {
        return false;
    }
    deliver
        .files
        .iter()
        .zip(references)
        .all(|(file, reference)| valid_local_file(file, reference))
}

/// Конверт сжатия: исходная команда с той же привязкой, команда и попытка
/// совпадают с CompactRequest, весь конверт укладывается в предел IPC.
pub fn valid_ipc_compact(value: &ipc::GoNativeCompact) -> bool {
    if check_ipc_message(value).is_err() || !outer_ipc_fits(26, value) {
        return false;
    }
    let (Some(binding), Some(compact), Some(command)) =
        (&value.binding, &value.compact, &value.command)
    else {
        return false;
    };
    if !valid_binding(binding)
        || !valid_command(command)
        || !canonical_uuid(&compact.command_id)
        || compact.dispatch_attempt == 0
        || i32::try_from(compact.dispatch_attempt).is_err()
        || compact.command_id != command.command_id
        || compact.dispatch_attempt != command.dispatch_attempt
    {
        return false;
    }
    let Some(command::Kind::GoNativeCompact(operation)) = &command.kind else {
        return false;
    };
    operation.binding.as_ref() == Some(binding)
}

/// Попутная проверка для тестов и вызывающих: те же пределы, что у
/// `check_deliver_input`, без отдельного пути в рантайме.
pub fn command_within_limits(command: &Command) -> bool {
    check_deliver_input(command).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::ipc::{self, ControlToSupervisor, control_to_supervisor};

    #[test]
    fn outer_ipc_len_matches_wrapped_control_to_supervisor_encoding() {
        let start = ipc::GoNativeStart {
            binding: Some(GoNativeExecutionBinding {
                profile_name: "demo-native".into(),
                harness: "opencode".into(),
                model: "opencode-go/demo".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let deliver = ipc::GoNativeDeliver {
            binding: start.binding.clone(),
            ..Default::default()
        };
        let compact = ipc::GoNativeCompact {
            binding: start.binding.clone(),
            ..Default::default()
        };
        let cases: [(u32, usize, ControlToSupervisor); 3] = [
            (
                24,
                outer_ipc_len(24, &start),
                ControlToSupervisor {
                    msg: Some(control_to_supervisor::Msg::GoNativeStart(start)),
                },
            ),
            (
                25,
                outer_ipc_len(25, &deliver),
                ControlToSupervisor {
                    msg: Some(control_to_supervisor::Msg::GoNativeDeliver(deliver)),
                },
            ),
            (
                26,
                outer_ipc_len(26, &compact),
                ControlToSupervisor {
                    msg: Some(control_to_supervisor::Msg::GoNativeCompact(compact)),
                },
            ),
        ];
        for (tag, expected, wrapped) in cases {
            assert_eq!(expected, wrapped.encoded_len(), "tag {tag}");
        }
    }
}
