//! Общие проверки именованного исполнения Go на границах воркера и сопровождения.
//!
//! Здесь нет секретов и путей из команд: проверяется только неизменяемая привязка
//! против реальной закреплённой версии локального реестра.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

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
    usage_only: &BTreeSet<String>,
) -> Result<(), &'static str> {
    if !canterlot_proto::limits::valid_go_binding(binding) {
        return Err("go_profile_binding_invalid");
    }
    if usage_only.contains(&binding.account) {
        return Err("unsupported_command");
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

/// Неизменяемая личность исполнения именованного Go: машина, харнесс,
/// аккаунт, профиль и ревизия входа. Модель и цена операции могут меняться
/// только явной согласованной командой ввода того же исполнения.
pub(crate) fn same_go_identity(a: &GoExecutionBinding, b: &GoExecutionBinding) -> bool {
    a.account == b.account
        && a.profile_id == b.profile_id
        && a.binding_revision == b.binding_revision
        && a.harness == b.harness
}

/// Точная привязка, вложенная в именованную команду, без проверки совпадения
/// с эффективным состоянием (её сверяет сопровождение перед передачей).
pub(crate) fn command_binding(command: &Command) -> Option<&GoExecutionBinding> {
    match command.kind.as_ref()? {
        command::Kind::GoStart(go) => go.binding.as_ref(),
        command::Kind::GoInput(go) => go.binding.as_ref(),
        command::Kind::GoSteer(go) => go.binding.as_ref(),
        _ => None,
    }
}

/// Проверка формы смены модели/цены для именованного ввода: неизменяемая
/// личность совпадает с эффективной, команда и настройки называют одну модель.
pub(crate) fn valid_go_input_switch(
    effective: &GoExecutionBinding,
    binding: &GoExecutionBinding,
    settings_model: Option<&str>,
) -> bool {
    if !same_go_identity(effective, binding) || !valid_binding_shape(binding) {
        return false;
    }
    let settings_model = settings_model.filter(|model| !model.is_empty());
    if binding == effective {
        return settings_model.is_none_or(|model| model == binding.model);
    }
    if binding.model != effective.model {
        settings_model == Some(binding.model.as_str())
    } else {
        // Смена только цены при той же модели не требует отдельной настройки модели.
        settings_model.is_none_or(|model| model == binding.model)
    }
}

/// Вливание (steer) не перенацеливает ни модель, ни цену: привязка обязана
/// точно совпадать с действующей, а собственных настроек модели быть не должно.
pub(crate) fn valid_go_steer_effective(
    effective: &GoExecutionBinding,
    binding: &GoExecutionBinding,
    settings_model: Option<&str>,
    other_settings_present: bool,
) -> bool {
    if binding != effective || !valid_binding_shape(binding) || other_settings_present {
        return false;
    }
    settings_model.is_none_or(str::is_empty)
}
