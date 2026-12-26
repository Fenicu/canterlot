//! Общие проверки именованного исполнения Go на границах воркера и сопровождения.
//!
//! Здесь нет секретов и путей из команд: проверяется только неизменяемая привязка
//! против реальной закреплённой версии локального реестра.

use std::{
    collections::BTreeSet,
    fmt,
    path::{Path, PathBuf},
};

use canterlot_proto::worker::v1::{Command, GoExecutionBinding, GoNativeExecutionBinding, command};

use crate::{
    config::WorkerConfig,
    go_profiles::{GoProfileError, GoProfiles},
    machine::go_native::{
        ExecutionProfileLeaseError, NativeProfile, NativeProfileExecutionLease,
        acquire_profile_execution_lease, check_root_policy, common_root_anchor,
        lexical_root_conflicts, read_persisted_native_identity,
    },
};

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

pub(crate) fn native_command_binding(command: &Command) -> Option<&GoNativeExecutionBinding> {
    match command.kind.as_ref()? {
        command::Kind::GoNativeStart(operation) => operation.binding.as_ref(),
        command::Kind::GoNativeInput(operation) => operation.binding.as_ref(),
        command::Kind::GoNativeSteer(operation) => operation.binding.as_ref(),
        command::Kind::GoNativeCompact(operation) => operation.binding.as_ref(),
        _ => None,
    }
}

/// Безопасный короткий отказ локальной границы нативного исполнения.
/// Варианты не несут путей, секретов, сырых ошибок и диагностики входа.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocalNativeBindingError {
    InvalidBinding,
    MachineMismatch,
    RestoreMismatch,
    ConfigMismatch,
    IdentityUnavailable,
    IdentityMismatch,
    RootInvalid,
    SourceUnavailable,
    SourceChanged,
    SourceRejected,
    Busy,
    LockUnavailable,
    WorkdirNotAllowed,
    WorkdirNotCanonical,
}

impl LocalNativeBindingError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::InvalidBinding => "local_native_binding_invalid",
            Self::MachineMismatch => "local_native_machine_mismatch",
            Self::RestoreMismatch => "local_native_restore_mismatch",
            Self::ConfigMismatch => "local_native_config_mismatch",
            Self::IdentityUnavailable => "local_native_identity_unavailable",
            Self::IdentityMismatch => "local_native_identity_mismatch",
            Self::RootInvalid => "local_native_root_invalid",
            Self::SourceUnavailable => "local_native_source_unavailable",
            Self::SourceChanged => "local_native_source_changed",
            Self::SourceRejected => "local_native_source_rejected",
            Self::Busy => "local_native_busy",
            Self::LockUnavailable => "local_native_lock_unavailable",
            Self::WorkdirNotAllowed => "workdir_not_allowed",
            Self::WorkdirNotCanonical => "workdir_not_canonical",
        }
    }
}

impl fmt::Display for LocalNativeBindingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for LocalNativeBindingError {}

fn map_source_error(error: GoProfileError) -> LocalNativeBindingError {
    match error {
        GoProfileError::RotationBusy => LocalNativeBindingError::Busy,
        GoProfileError::SourceMissing | GoProfileError::NotFound => {
            LocalNativeBindingError::SourceUnavailable
        }
        GoProfileError::RevisionStale | GoProfileError::SourceChanged => {
            LocalNativeBindingError::SourceChanged
        }
        _ => LocalNativeBindingError::SourceRejected,
    }
}

/// Полная локальная сверка закрепления без открытия ключа и без записи:
/// структура, машина и поколение восстановления, действующая секция профиля
/// с точными харнессом, ревизией и источником, существующая запись личности с
/// тем же именем/харнессом/корнем/идентификатором и приметой корня, политика
/// корня и метаданные точной тройки источника в текущем реестре.
fn validate_local_binding(
    config: &WorkerConfig,
    binding: &GoNativeExecutionBinding,
) -> Result<NativeProfile, LocalNativeBindingError> {
    if !canterlot_proto::go_native_execution::valid_binding(binding) {
        return Err(LocalNativeBindingError::InvalidBinding);
    }
    if binding.target_machine_id != config.machine_id.to_string() {
        return Err(LocalNativeBindingError::MachineMismatch);
    }
    if binding.restore_generation != config.restore_generation.to_string() {
        return Err(LocalNativeBindingError::RestoreMismatch);
    }
    let configured = config
        .go_profiles
        .get(&binding.profile_name)
        .ok_or(LocalNativeBindingError::ConfigMismatch)?;
    if configured.harness() != Some(binding.harness.as_str())
        || configured.revision != binding.native_revision
        || configured.usage_source != binding.usage_source
    {
        return Err(LocalNativeBindingError::ConfigMismatch);
    }
    let profile = verified_native_identity(config, &binding.profile_name)?;
    if profile.native_profile_id != binding.native_profile_id {
        return Err(LocalNativeBindingError::IdentityMismatch);
    }
    GoProfiles::new(&config.data_dir)
        .verify_pinned_source_metadata_nonblocking(
            &binding.usage_source,
            &binding.source_profile_id,
            &binding.source_binding_revision,
        )
        .map_err(map_source_error)?;
    Ok(profile)
}

/// Проверяет уже сохранённую личность и её фактический корень без записи.
fn verified_native_identity(
    config: &WorkerConfig,
    name: &str,
) -> Result<NativeProfile, LocalNativeBindingError> {
    let configured = config
        .go_profiles
        .get(name)
        .ok_or(LocalNativeBindingError::ConfigMismatch)?;
    let root = configured
        .root_path()
        .ok_or(LocalNativeBindingError::ConfigMismatch)?;
    let harness = configured
        .harness()
        .ok_or(LocalNativeBindingError::ConfigMismatch)?;
    let roots: Vec<(String, PathBuf)> = config
        .go_profiles
        .iter()
        .filter_map(|(name, cfg)| {
            cfg.harness()?;
            Some((name.clone(), cfg.root_path()?.to_path_buf()))
        })
        .collect();
    if lexical_root_conflicts(&roots).contains(name) {
        return Err(LocalNativeBindingError::RootInvalid);
    }
    let all_roots: Vec<PathBuf> = roots.into_iter().map(|(_, root)| root).collect();
    let anchor = common_root_anchor(&all_roots).ok_or(LocalNativeBindingError::RootInvalid)?;
    let identity = read_persisted_native_identity(&config.data_dir, name)
        .map_err(|_| LocalNativeBindingError::IdentityUnavailable)?;
    if identity.profile_name != name || identity.harness != harness || identity.root != root {
        return Err(LocalNativeBindingError::IdentityMismatch);
    }
    let policy = check_root_policy(harness, root, &anchor, Some(identity.root_identity));
    if !policy.valid || policy.binding != Some(identity.root_identity) {
        return Err(LocalNativeBindingError::RootInvalid);
    }
    Ok(NativeProfile {
        profile_name: name.to_owned(),
        harness: harness.to_owned(),
        root: identity.root,
        revision: configured.revision.clone(),
        usage_source: configured.usage_source.clone(),
        native_profile_id: identity.native_profile_id,
        root_identity: Some(identity.root_identity),
        usable: true,
    })
}

pub(crate) fn has_verified_native_identity(config: &WorkerConfig) -> bool {
    config
        .go_profiles
        .keys()
        .any(|name| verified_native_identity(config, name).is_ok())
}

/// Удерживаемый локальный профиль исполнения: сохранённые локальные закрепления
/// и разделяемый замок профиля. Замок освобождается при удалении значения.
// Точка входа для будущего сопровождения: в этом срезе вызовов в рантайме нет.
#[allow(dead_code)]
pub(crate) struct LocalNativeExecutionProfile {
    profile: NativeProfile,
    binding: GoNativeExecutionBinding,
    _guard: NativeProfileExecutionLease,
}

// Точка входа для будущего сопровождения: в этом срезе вызовов в рантайме нет.
#[allow(dead_code)]
impl LocalNativeExecutionProfile {
    pub(crate) fn profile(&self) -> &NativeProfile {
        &self.profile
    }

    /// Повторная сверка удержанных закреплений и действующего состояния на
    /// месте, без повторного взятия собственного замка исполнения.
    pub(crate) fn revalidate(&self, config: &WorkerConfig) -> Result<(), LocalNativeBindingError> {
        let profile = validate_local_binding(config, &self.binding)?;
        if profile != self.profile {
            return Err(LocalNativeBindingError::IdentityMismatch);
        }
        Ok(())
    }
}

/// Взять локальную границу исполнения подготовленного нативного профиля.
/// Сверка повторяется после неблокирующего взятия разделяемого замка; отказ
/// любой проверки освобождает замок и закрывает попытку без создания или
/// исправления личностей, без открытия ключа и без запуска CLI.
// Функция синхронная: будущие асинхронные вызовы обязаны уходить в блокирующий
// пул (spawn_blocking), а не выполняться прямо на исполнителе.
#[allow(dead_code)]
pub(crate) fn acquire_local_native_execution_profile(
    config: &WorkerConfig,
    binding: &GoNativeExecutionBinding,
) -> Result<LocalNativeExecutionProfile, LocalNativeBindingError> {
    let expected = validate_local_binding(config, binding)?;
    let guard = acquire_profile_execution_lease(&config.data_dir, &binding.native_profile_id)
        .map_err(|error| match error {
            ExecutionProfileLeaseError::Busy => LocalNativeBindingError::Busy,
            ExecutionProfileLeaseError::Unavailable => LocalNativeBindingError::LockUnavailable,
        })?;
    let profile = validate_local_binding(config, binding)?;
    if profile != expected {
        return Err(LocalNativeBindingError::IdentityMismatch);
    }
    Ok(LocalNativeExecutionProfile {
        profile,
        binding: binding.clone(),
        _guard: guard,
    })
}
