//! Проверки перед обновлением: сам updater и его окружение, версии, воспроизведение
//! запуска владельца и свободное место. Всё, что не совпало, — отказ с машинным кодом;
//! установка до отказа не меняется.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::Value;

use crate::{
    cli::Version,
    updater::{
        docker::{Compose, Container, Docker},
        record::RunRecord,
    },
};

/// Коды отказа API. Набор зафиксирован контрактом с хабом.
pub mod codes {
    pub const RUNNING: &str = "running";
    pub const HALF_UPDATED: &str = "half_updated";
    pub const DOWNGRADE_REFUSED: &str = "downgrade_refused";
    pub const UNKNOWN_RELEASE: &str = "unknown_release";
    pub const NO_RESTORE: &str = "no_restore";
    pub const ENVIRONMENT_MISMATCH: &str = "environment_mismatch";
    pub const LOW_DISK: &str = "low_disk";
    pub const VERIFY_FAILED: &str = "verify_failed";
    pub const FILE_DROPPED: &str = "file_dropped";
    /// Подготовка не уложилась в срок ответа хабу.
    pub const PREPARE_TIMEOUT: &str = "prepare_timeout";
    pub const UNAVAILABLE: &str = "unavailable";
    /// Не тело запроса: неверный `request_id` (не входит в коды `/apply` хаба).
    pub const BAD_REQUEST: &str = "bad_request";
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: &'static str,
    /// Имена, а не значения: в окружении и путях бывают секреты.
    pub detail: Option<String>,
}

impl Refusal {
    pub fn new(code: &'static str) -> Self {
        Self { code, detail: None }
    }

    pub fn with_detail(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: Some(detail.into()),
        }
    }

    /// Строка журнала: код и подробность. Подробность — только имена, без значений
    /// окружения и путей владельца.
    pub fn summary(&self) -> String {
        match &self.detail {
            Some(detail) => format!("{}: {detail}", self.code),
            None => self.code.to_owned(),
        }
    }
}

/// Итог самопроверки. Недоступность — это не ошибка процесса: `serve` продолжает
/// отвечать `/status`, а `/apply` отказывает кодом `unavailable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfCheck {
    pub available: bool,
    pub reason: Option<String>,
    pub installed: Option<Version>,
    pub self_id: String,
    pub self_image: String,
    pub project: String,
    pub install_host: PathBuf,
    pub workdir: PathBuf,
    pub config_files: Vec<PathBuf>,
    pub env_file: Option<PathBuf>,
    /// Домашний каталог хоста: по нему compose раскрывает `~` в путях томов.
    pub home: Option<PathBuf>,
    /// Настоящее имя тома состояния: его монтирует проверка вместо пути `/state` хоста.
    pub state_volume: String,
    /// Настоящее имя тома сокета.
    pub run_volume: String,
}

impl SelfCheck {
    fn unavailable(reason: &str) -> Self {
        Self {
            available: false,
            reason: Some(reason.into()),
            installed: None,
            self_id: String::new(),
            self_image: String::new(),
            project: String::new(),
            install_host: PathBuf::new(),
            workdir: PathBuf::new(),
            config_files: Vec::new(),
            env_file: None,
            home: None,
            state_volume: String::new(),
            run_volume: String::new(),
        }
    }

    pub fn refusal(&self) -> Refusal {
        Refusal::with_detail(
            codes::UNAVAILABLE,
            self.reason.as_deref().unwrap_or("unavailable"),
        )
    }
}

pub async fn self_check(docker: &Docker, install: &Path) -> SelfCheck {
    let hostname = std::env::var("HOSTNAME").ok();
    let home = std::env::var_os("CANTERLOT_HOST_HOME").map(PathBuf::from);
    self_check_with(docker, install, hostname.as_deref(), home.as_deref()).await
}

/// `hostname` — имя контейнера, в котором работает этот процесс; `home` — домашний
/// каталог владельца на хосте. Оба значения приходят из окружения compose, не от хаба.
pub async fn self_check_with(
    docker: &Docker,
    install: &Path,
    hostname: Option<&str>,
    home: Option<&Path>,
) -> SelfCheck {
    // Версию читаем до Docker: она ещё пригодится в отчёте о недоступности.
    let installed = compose_header_version(install.join("compose.yaml"));
    let info = match docker.info().await {
        Ok(info) => info,
        Err(_) => {
            return SelfCheck {
                installed,
                ..SelfCheck::unavailable("docker_unavailable")
            };
        }
    };
    if info.os_type != "linux" {
        return SelfCheck::unavailable("not_linux");
    }
    if !matches!(info.architecture.as_str(), "x86_64" | "amd64") {
        return SelfCheck::unavailable("unsupported_arch");
    }
    if info
        .security_options
        .iter()
        .any(|option| option.eq_ignore_ascii_case("name=rootless"))
    {
        return SelfCheck::unavailable("rootless_docker");
    }
    if info
        .security_options
        .iter()
        .any(|option| option.contains("userns"))
    {
        return SelfCheck::unavailable("userns_remap");
    }
    if info
        .operating_system
        .to_ascii_lowercase()
        .contains("docker desktop")
    {
        return SelfCheck::unavailable("docker_desktop");
    }
    let version = match docker.version().await {
        Ok(version) => version,
        Err(_) => return SelfCheck::unavailable("docker_version_unavailable"),
    };
    if version.server.os != "linux" {
        return SelfCheck::unavailable("not_linux");
    }
    let (Some(server), Some(min), Some(client)) = (
        api_version(&version.server.api_version),
        api_version(&version.server.min_api_version),
        api_version(&version.client.api_version),
    ) else {
        return SelfCheck::unavailable("docker_api_unknown");
    };
    if server < min || server > client {
        return SelfCheck::unavailable("docker_api_unsupported");
    }
    let Some(hostname) = hostname.filter(|name| !name.is_empty()) else {
        return SelfCheck::unavailable("hostname_unknown");
    };
    let containers = match docker.inspect(hostname).await {
        Ok(containers) => containers,
        Err(_) => return SelfCheck::unavailable("self_container_missing"),
    };
    let Some(own) = containers.into_iter().find(|container| {
        container
            .config
            .labels
            .get("com.docker.compose.service")
            .is_some_and(|service| service == "updater")
    }) else {
        return SelfCheck::unavailable("self_container_missing");
    };
    if own.id.is_empty() || own.config.image.is_empty() {
        return SelfCheck::unavailable("self_container_incomplete");
    }
    let label = |name: &str| own.config.labels.get(name).cloned().unwrap_or_default();
    let project = label("com.docker.compose.project");
    if project.is_empty() {
        return SelfCheck::unavailable("compose_labels_missing");
    }
    let workdir = PathBuf::from(label("com.docker.compose.project.working_dir"));
    let config_files: Vec<PathBuf> = label("com.docker.compose.project.config_files")
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(PathBuf::from)
        .collect();
    if workdir.as_os_str().is_empty() || config_files.is_empty() {
        return SelfCheck::unavailable("compose_labels_missing");
    }
    let Some(install_host) = own
        .mounts
        .iter()
        .find(|mount| mount.destination == "/install")
        .map(|mount| PathBuf::from(&mount.source))
    else {
        return SelfCheck::unavailable("install_not_mounted");
    };
    if install_host.as_os_str().is_empty() || !install_host.is_absolute() {
        return SelfCheck::unavailable("install_not_mounted");
    }
    if trim_slashes(&workdir) != trim_slashes(&install_host) {
        return SelfCheck::unavailable("working_dir_mismatch");
    }
    let volume = |destination: &str| {
        own.mounts
            .iter()
            .find(|mount| mount.destination == destination && mount.kind == "volume")
            .map(|mount| mount.name.clone())
            .filter(|name| !name.is_empty())
    };
    let Some(state_volume) = volume("/state") else {
        return SelfCheck::unavailable("state_volume_missing");
    };
    let Some(run_volume) = volume("/run/updater") else {
        return SelfCheck::unavailable("run_volume_missing");
    };
    // Файлы выпуска лежат в каталоге установки; иначе helper не смонтирует их по тем же путям.
    if config_files
        .iter()
        .any(|file| !file.starts_with(&install_host))
    {
        return SelfCheck::unavailable("config_files_outside_install");
    }
    let Some(home) = home.filter(|home| !home.as_os_str().is_empty()) else {
        return SelfCheck::unavailable("host_home_missing");
    };
    let env_file = {
        let raw = label("com.docker.compose.project.environment_file");
        let first = raw.split(',').map(str::trim).find(|part| !part.is_empty());
        first.map(PathBuf::from)
    };
    SelfCheck {
        available: true,
        reason: None,
        installed,
        self_id: own.id,
        self_image: own.config.image,
        project,
        install_host,
        workdir,
        config_files,
        env_file,
        home: Some(home.to_path_buf()),
        state_volume,
        run_volume,
    }
}

fn trim_slashes(path: &Path) -> String {
    path.to_string_lossy().trim_end_matches('/').to_owned()
}

/// Сравнимая версия API Docker: `1.47` → (1, 47).
fn api_version(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split('.');
    Some((
        parts.next()?.parse().ok()?,
        parts.next().unwrap_or("0").parse().ok()?,
    ))
}

/// Версия из первой строки файла выпуска: `# canterlot X.Y.Z: …`.
pub fn header_version(text: &str) -> Option<Version> {
    let first = text.lines().next()?;
    let rest = first.strip_prefix("# canterlot ")?;
    let token = rest
        .split(|ch: char| ch.is_whitespace() || ch == ':')
        .next()?;
    Version::parse(token).ok()
}

pub fn compose_header_version(path: impl AsRef<Path>) -> Option<Version> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| header_version(&text))
}

/// Повтор — только неудачный прогон той же цели, который уже заменял файлы.
/// Отказ до замены (проверка окружения, скачивание, диск) повторяется целиком.
pub fn is_retry(previous: Option<&RunRecord>, target: &Version) -> bool {
    previous.is_some_and(|record| {
        record.target == target.as_str()
            && record.state == crate::updater::record::State::Failed
            && record.files_replaced
    })
}

/// Правила версий и повторной попытки. `installed` — файл установки, `hub` — версия
/// работающего хаба, `target` — запрошенная цель.
pub fn check_versions(
    installed: &Version,
    hub: &Version,
    target: &Version,
    previous: Option<&RunRecord>,
) -> Result<(), Refusal> {
    let retry = is_retry(previous, target);
    if installed != hub && !retry {
        return Err(Refusal::with_detail(
            codes::HALF_UPDATED,
            format!("installed {} but the hub runs {}", installed, hub),
        ));
    }
    // Равная цель допустима только как повтор: файлы могли уже замениться,
    // а хаб остаться старым (прогон прервался до решения helper).
    if target.key() < installed.key() || (target.key() == installed.key() && !retry) {
        return Err(Refusal::with_detail(
            codes::DOWNGRADE_REFUSED,
            format!("installed {}, requested {}", installed, target),
        ));
    }
    if let Some(record) = previous
        && record.state == crate::updater::record::State::Failed
        && record.sticky_no_restore
        && record.target != target.as_str()
        // Упавшая цель уже работает на хосте: ручное вмешательство удалось, запрет снят.
        && !(record.target == installed.as_str() && installed == hub)
    {
        // Цель после точки невозврата отказала: новая цель без ручного вмешательства запрещена.
        return Err(Refusal::with_detail(
            codes::NO_RESTORE,
            format!(
                "target {} failed after migrations; retry it or fix the host",
                record.target
            ),
        ));
    }
    Ok(())
}

/// Воспроизведённый запуск владельца: compose-файлы, окружение и контейнеры проекта.
#[derive(Debug, Clone)]
pub struct Environment {
    pub compose: Compose,
    pub containers: Vec<Container>,
    pub services: BTreeMap<String, ServiceConfig>,
}

impl Environment {
    pub fn postgres(&self) -> Option<&Container> {
        self.containers.iter().find(|container| {
            !is_oneoff(container)
                && container
                    .config
                    .labels
                    .get("com.docker.compose.service")
                    .is_some_and(|service| service == "postgres")
        })
    }

    /// Образы сервисов из нового compose-файла, без повторов.
    pub fn images(&self) -> Vec<String> {
        let mut images: Vec<String> = self
            .services
            .values()
            .map(|service| service.image.clone())
            .filter(|image| !image.is_empty())
            .collect();
        images.sort();
        images.dedup();
        images
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ComposeConfig {
    #[serde(default)]
    pub services: BTreeMap<String, ServiceConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ServiceConfig {
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub environment: Option<Value>,
    #[serde(default)]
    pub volumes: Vec<VolumeConfig>,
    #[serde(default)]
    pub ports: Vec<Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct VolumeConfig {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub target: String,
}

/// Запускает `docker compose config` в одноразовом контейнере: serve видит файлы только
/// в `/install`, а владельцу нужны пути хоста и его `HOME`. Вывод наружу не печатается.
pub async fn reproduce(
    docker: &Docker,
    check: &SelfCheck,
    state: &Path,
    compare_with_running: bool,
) -> Result<Environment, Refusal> {
    let ids = docker
        .project_ids(&check.project, true)
        .await
        .map_err(|_| Refusal::with_detail(codes::ENVIRONMENT_MISMATCH, "project_unreadable"))?;
    let containers = docker
        .inspect_many(&ids)
        .await
        .map_err(|_| Refusal::with_detail(codes::ENVIRONMENT_MISMATCH, "project_unreadable"))?;
    let compose = Compose {
        project: check.project.clone(),
        workdir: check.workdir.clone(),
        files: check.config_files.clone(),
        env_file: check.env_file.clone(),
        home: check.home.clone(),
    };
    let args = config_helper_argv(check, state);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = docker
        .run(crate::updater::docker::Invocation::args(&refs))
        .await
        .map_err(|_| Refusal::with_detail(codes::ENVIRONMENT_MISMATCH, "compose_config_failed"))?;
    if !output.succeeded() {
        return Err(Refusal::with_detail(
            codes::ENVIRONMENT_MISMATCH,
            "compose_config_failed",
        ));
    }
    let config: ComposeConfig = serde_json::from_str(&output.stdout).map_err(|_| {
        Refusal::with_detail(codes::ENVIRONMENT_MISMATCH, "compose_config_unreadable")
    })?;
    if compare_with_running {
        let differences = compare(&config, &containers);
        if !differences.is_empty() {
            return Err(Refusal::with_detail(
                codes::ENVIRONMENT_MISMATCH,
                differences.join(", "),
            ));
        }
    }
    Ok(Environment {
        compose,
        containers,
        services: config.services,
    })
}

/// argv одноразового контейнера, который печатает нормализованный compose-файл.
pub fn config_helper_argv(check: &SelfCheck, _state: &Path) -> Vec<String> {
    let mut args: Vec<String> = [
        "run",
        "--rm",
        "--network",
        "none",
        "--read-only",
        "--tmpfs",
        "/tmp",
        "--security-opt",
        "no-new-privileges",
        "--cap-drop",
        "ALL",
        "--entrypoint",
        "docker",
    ]
    .iter()
    .map(|arg| (*arg).to_owned())
    .collect();
    if let Some(home) = &check.home {
        args.push("-e".into());
        args.push(format!("HOME={}", home.display()));
    }
    let install = check.install_host.display();
    args.push("-v".into());
    args.push(format!("{install}:{install}:ro"));
    if let Some(env_file) = &check.env_file
        && !env_file.starts_with(&check.install_host)
    {
        args.push("-v".into());
        args.push(format!("{}:{}:ro", env_file.display(), env_file.display()));
    }
    args.push("-w".into());
    args.push(check.workdir.display().to_string());
    args.push(check.self_image.clone());
    args.extend(check.compose_args(&["config", "--format", "json"]));
    args
}

impl SelfCheck {
    fn compose_args(&self, tail: &[&str]) -> Vec<String> {
        let compose = Compose {
            project: self.project.clone(),
            workdir: self.workdir.clone(),
            files: self.config_files.clone(),
            env_file: self.env_file.clone(),
            home: self.home.clone(),
        };
        compose.args(tail)
    }
}

fn compare(config: &ComposeConfig, containers: &[Container]) -> Vec<String> {
    let mut running: BTreeMap<&str, &Container> = BTreeMap::new();
    for container in containers {
        // Контейнер `docker compose run` живёт рядом с настоящим сервисом и мог бы
        // подменить его в сравнении: у него та же метка сервиса и другое окружение.
        if is_oneoff(container) {
            continue;
        }
        if let Some(service) = container.config.labels.get("com.docker.compose.service") {
            running.insert(service, container);
        }
    }
    let mut differences = BTreeSet::new();
    // Сам updater не сравнивается: его окружение задаёт этот же файл, а образ меняется обновлением.
    for (name, service) in &config.services {
        if name == "updater" {
            continue;
        }
        // Объявленный, но не запущенный сервис — не расхождение: `docker container prune`
        // убирает завершённые one-shot (`init`, `secrets`), и их отсутствие нормально.
        let Some(container) = running.get(name.as_str()) else {
            continue;
        };
        if service.image != container.config.image {
            differences.insert(format!("{name}:image"));
        }
        compare_binds(name, service, container, &mut differences);
        compare_environment(name, service, container, &mut differences);
        compare_ports(name, service, container, &mut differences);
    }
    for name in running.keys() {
        if *name != "updater" && !config.services.contains_key(*name) {
            differences.insert(format!("{name}:service"));
        }
    }
    differences.into_iter().collect()
}

fn compare_binds(
    name: &str,
    service: &ServiceConfig,
    container: &Container,
    differences: &mut BTreeSet<String>,
) {
    let declared: BTreeMap<&str, &str> = service
        .volumes
        .iter()
        .filter(|volume| volume.kind == "bind")
        .map(|volume| (volume.target.as_str(), volume.source.as_str()))
        .collect();
    let mounted: BTreeMap<&str, &str> = container
        .mounts
        .iter()
        .filter(|mount| mount.kind == "bind")
        .map(|mount| (mount.destination.as_str(), mount.source.as_str()))
        .collect();
    for (target, source) in &declared {
        match mounted.get(target) {
            Some(actual) if actual == source => {}
            _ => {
                differences.insert(format!("{name}:{target}"));
            }
        }
    }
    // Привязка, которая есть у контейнера, но исчезла из текущего файла: после
    // пересоздания владелец потерял бы доступ к каталогу.
    for target in mounted.keys() {
        if !declared.contains_key(target) {
            differences.insert(format!("{name}:{target}"));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct PortEntry {
    key: String,
    host_ip: String,
    published: String,
}

fn compare_ports(
    name: &str,
    service: &ServiceConfig,
    container: &Container,
    differences: &mut BTreeSet<String>,
) {
    let declared = declared_ports(service);
    let mut actual = BTreeSet::new();
    for (key, bindings) in &container.host_config.port_bindings {
        for binding in bindings.iter().flatten() {
            if binding.host_port.is_empty() {
                continue;
            }
            actual.insert(PortEntry {
                key: key.clone(),
                host_ip: normalize_ip(&binding.host_ip),
                published: binding.host_port.clone(),
            });
        }
    }
    for port in &declared {
        let matches = actual.iter().any(|entry| {
            entry.key == port.key
                && entry.published == port.published
                && (port.host_ip.is_empty() || port.host_ip == entry.host_ip)
        });
        if !matches {
            differences.insert(format!("{name}:port/{}", port.key));
        }
    }
    for entry in &actual {
        if !declared.iter().any(|port| port.key == entry.key) {
            differences.insert(format!("{name}:port/{}", entry.key));
        }
    }
}

fn declared_ports(service: &ServiceConfig) -> Vec<PortEntry> {
    let mut ports = Vec::new();
    for port in &service.ports {
        let Some(object) = port.as_object() else {
            continue;
        };
        let target = object
            .get("target")
            .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()));
        let Some(target) = target else { continue };
        let protocol = object
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("tcp");
        let published = object
            .get("published")
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string())
            })
            .unwrap_or_default();
        if published.is_empty() {
            continue;
        }
        ports.push(PortEntry {
            key: format!("{target}/{protocol}"),
            host_ip: normalize_ip(object.get("host_ip").and_then(Value::as_str).unwrap_or("")),
            published,
        });
    }
    ports
}

fn normalize_ip(ip: &str) -> String {
    match ip {
        "" | "0.0.0.0" | "::" => "0.0.0.0".into(),
        other => other.into(),
    }
}

/// Контейнер разового `docker compose run`: метка `com.docker.compose.oneoff=true`.
fn is_oneoff(container: &Container) -> bool {
    container
        .config
        .labels
        .get("com.docker.compose.oneoff")
        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

fn compare_environment(
    name: &str,
    service: &ServiceConfig,
    container: &Container,
    differences: &mut BTreeSet<String>,
) {
    let declared = declared_environment(service);
    let actual: BTreeSet<&str> = container.config.env.iter().map(String::as_str).collect();
    for (key, value) in declared {
        match value {
            // Переменная обнулилась при текущей интерполяции, а в контейнере значение есть:
            // владелец задал его только в своей оболочке, и повтор это не воспроизведёт.
            None => {
                let present = actual.iter().any(|entry| {
                    entry
                        .strip_prefix(&format!("{key}="))
                        .is_some_and(|value| !value.is_empty())
                });
                if present {
                    differences.insert(format!("{name}:{key}"));
                }
            }
            Some(value) => {
                let expected = format!("{key}={value}");
                if !actual.contains(expected.as_str()) {
                    differences.insert(format!("{name}:{key}"));
                }
            }
        }
    }
}

fn declared_environment(service: &ServiceConfig) -> Vec<(String, Option<String>)> {
    let mut declared = Vec::new();
    match &service.environment {
        Some(Value::Object(map)) => {
            for (key, value) in map {
                match value {
                    Value::Null => declared.push((key.clone(), None)),
                    Value::String(text) => {
                        declared.push((key.clone(), Some(unescape_dollars(text))))
                    }
                    other => declared.push((key.clone(), Some(other.to_string()))),
                }
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(text) = item.as_str()
                    && let Some((key, value)) = text.split_once('=')
                {
                    declared.push((key.to_owned(), Some(unescape_dollars(value))));
                }
            }
        }
        _ => {}
    }
    declared
}

/// `docker compose config` печатает литеральный `$` снова как `$$`, чтобы вывод можно
/// было подать на вход: в контейнере значение уже с одним `$`. Без этого владелец с
/// `$$` в значении получал ложное расхождение окружения.
fn unescape_dollars(value: &str) -> String {
    value.replace("$$", "$")
}

/// Место на диске: образы новой версии, текущая база с запасом 20 % и 1 ГиБ сверху.
pub async fn check_disk(
    docker: &Docker,
    check: &SelfCheck,
    env: &Environment,
    images: &[String],
) -> Result<(), Refusal> {
    let info = docker
        .info()
        .await
        .map_err(|_| Refusal::with_detail(codes::LOW_DISK, "disk_unreadable"))?;
    let root = info.docker_root_dir;
    if root.is_empty() {
        return Err(Refusal::with_detail(codes::LOW_DISK, "disk_unreadable"));
    }
    let backups_volume = format!("{}_backups", check.project);
    let backups = docker
        .volume_mountpoint(&backups_volume)
        .await
        .map_err(|_| Refusal::with_detail(codes::LOW_DISK, "disk_unreadable"))?;
    if root == "/" || backups == "/" {
        return Err(Refusal::with_detail(codes::LOW_DISK, "disk_unreadable"));
    }
    let mut args: Vec<String> = [
        "run",
        "--rm",
        "--network",
        "none",
        "--read-only",
        "--entrypoint",
        "df",
    ]
    .iter()
    .map(|arg| (*arg).to_owned())
    .collect();
    // Монтируем в собственные точки: путь хоста не должен заменять корень образа.
    for (host, target) in [(&root, "/check/docker"), (&backups, "/check/backups")] {
        args.push("-v".into());
        args.push(format!("{host}:{target}:ro"));
    }
    args.push(check.self_image.clone());
    args.extend(["-P", "-B1", "/check/docker", "/check/backups"].map(str::to_owned));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = docker
        .run(crate::updater::docker::Invocation::args(&refs))
        .await
        .map_err(|_| Refusal::with_detail(codes::LOW_DISK, "disk_unreadable"))?;
    if !output.succeeded() {
        return Err(Refusal::with_detail(codes::LOW_DISK, "disk_unreadable"));
    }
    let Some(free) = min_available(&output.stdout) else {
        return Err(Refusal::with_detail(codes::LOW_DISK, "disk_unreadable"));
    };
    let db_bytes = database_bytes(docker, env)
        .await
        .map_err(|()| Refusal::with_detail(codes::LOW_DISK, "db_size_unknown"))?;
    let mut image_bytes = 0u64;
    for image in images {
        let size = match docker.image_size(image).await {
            Some(size) => Some(size),
            None => docker.local_image_size(image).await,
        };
        let Some(size) = size else {
            return Err(Refusal::with_detail(
                codes::LOW_DISK,
                format!("image_size_unknown: {image}"),
            ));
        };
        image_bytes = image_bytes.saturating_add(size);
    }
    let needed = image_bytes
        .saturating_add(db_bytes.saturating_mul(12) / 10)
        .saturating_add(1024 * 1024 * 1024);
    if free < needed {
        return Err(Refusal::with_detail(
            codes::LOW_DISK,
            format!("{free} bytes free, at least {needed} needed"),
        ));
    }
    Ok(())
}

/// Минимум колонки Available по всем строкам `df -P -B1`.
fn min_available(stdout: &str) -> Option<u64> {
    let mut values = stdout
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().nth(3))
        .filter_map(|value| value.parse::<u64>().ok());
    let mut minimum = values.next()?;
    for value in values {
        minimum = minimum.min(value);
    }
    Some(minimum)
}

/// Размер кластера PostgreSQL. Неизвестный размер — отказ: без него запас на диске
/// может оказаться меньше, чем нужно для pull и дампа.
async fn database_bytes(docker: &Docker, env: &Environment) -> Result<u64, ()> {
    let postgres = env.postgres().ok_or(())?;
    let id = postgres.id.as_str();
    let output = docker
        .run(crate::updater::docker::Invocation::args(&[
            "exec",
            id,
            "du",
            "-sb",
            "/var/lib/postgresql",
        ]))
        .await
        .map_err(|_| ())?;
    if !output.succeeded() {
        return Err(());
    }
    output
        .stdout
        .split_whitespace()
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusal_summary_names_code_and_detail() {
        assert_eq!(
            Refusal::with_detail(codes::ENVIRONMENT_MISMATCH, "worker:/workspace").summary(),
            "environment_mismatch: worker:/workspace"
        );
        assert_eq!(Refusal::new(codes::RUNNING).summary(), "running");
    }
}
