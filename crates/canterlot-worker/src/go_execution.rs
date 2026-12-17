//! Общие проверки именованного исполнения Go на границах воркера и сопровождения.
//!
//! Здесь нет секретов и путей из команд: проверяется только неизменяемая привязка
//! против реальной закреплённой версии локального реестра.

use std::path::{Path, PathBuf};

use canterlot_proto::worker::v1::{Command, GoExecutionBinding, command};

use crate::go_profiles::{GoProfileError, GoProfiles};

/// Совпадающая именованная команда без обращения к старому пути запуска/ввода.
pub(crate) fn named_kind(command: &Command) -> Option<NamedCommandKind> {
    match command.kind.as_ref()? {
        command::Kind::GoStart(_) => Some(NamedCommandKind::Start),
        command::Kind::GoInput(_) => Some(NamedCommandKind::Input),
        command::Kind::GoSteer(_) => Some(NamedCommandKind::Steer),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NamedCommandKind {
    Start,
    Input,
    Steer,
}

/// Корень данных из каталога исполнения `<data_dir>/executions/<uuid>`.
/// Ничего не выбирается из сообщений хаба: путь уже проверен воркером.
pub(crate) fn data_dir_from_exec_dir(exec_dir: &Path) -> Result<PathBuf, &'static str> {
    let parent = exec_dir.parent().ok_or("go_profile_binding_invalid")?;
    if parent.file_name().and_then(|name| name.to_str()) != Some("executions") {
        return Err("go_profile_binding_invalid");
    }
    let data = parent.parent().ok_or("go_profile_binding_invalid")?;
    if !data.is_absolute() {
        return Err("go_profile_binding_invalid");
    }
    Ok(data.to_path_buf())
}

/// Сверяет точную закреплённую версию реестра и читаемость ключа под её
/// разделяемой арендой. Ключ не возвращается и не задерживается.
pub(crate) fn verify_registry_binding(
    data_dir: &Path,
    binding: &GoExecutionBinding,
) -> Result<(), &'static str> {
    if !canterlot_proto::limits::valid_go_binding(binding) {
        return Err("go_profile_binding_invalid");
    }
    let profiles = GoProfiles::new(data_dir);
    let lease = profiles
        .acquire_pinned_nonblocking(
            &binding.account,
            &binding.profile_id,
            &binding.binding_revision,
        )
        .map_err(|error| error.code())?;
    if lease.account() != binding.account
        || lease.profile_id() != binding.profile_id
        || lease.binding_revision() != binding.binding_revision
    {
        return Err("go_profile_binding_invalid");
    }
    if !lease
        .harnesses()
        .iter()
        .any(|harness| harness == &binding.harness)
    {
        return Err("go_profile_harness_disabled");
    }
    lease
        .read_key_bounded_nonblocking()
        .map_err(|error| error.code())?;
    Ok(())
}

/// Стабильный код ошибки реестра для коротких машинных причин.
#[allow(dead_code)]
pub(crate) fn profile_error_code(error: GoProfileError) -> &'static str {
    error.code()
}

pub(crate) fn canonical_uuid(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|id| !id.is_nil() && id.to_string() == value)
}

pub(crate) fn valid_go_model(model: &str) -> bool {
    let Some(id) = model.strip_prefix("opencode-go/") else {
        return false;
    };
    !id.is_empty()
        && !id.contains('/')
        && !id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '*')
}

pub(crate) fn valid_binding_shape(binding: &GoExecutionBinding) -> bool {
    canterlot_proto::limits::valid_go_binding(binding)
        && canonical_uuid(&binding.profile_id)
        && canonical_uuid(&binding.binding_revision)
        && valid_go_model(&binding.model)
}
