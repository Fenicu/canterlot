//! Вызов Docker CLI обновлением. Программа задаётся путём, поэтому тесты подставляют
//! скрипт-заглушку и настоящий демон не трогается. Секреты сюда не передаются.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::{Deserialize, de::DeserializeOwned};
use tokio::{process::Command, time::timeout};

use crate::error::CtlError;

/// Пределы одного вызова Docker CLI, если вызывающий не задал свои.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug)]
pub struct Docker {
    program: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    pub fn succeeded(&self) -> bool {
        self.status == 0
    }

    pub fn stdout_text(&self) -> &str {
        self.stdout.trim()
    }
}

/// Один вызов CLI: argv, каталог, окружение и предел времени.
pub struct Invocation<'a> {
    args: &'a [&'a str],
    cwd: Option<&'a Path>,
    env: &'a [(String, String)],
    timeout: Option<Duration>,
}

impl<'a> Invocation<'a> {
    pub fn args(args: &'a [&'a str]) -> Self {
        Self {
            args,
            cwd: None,
            env: &[],
            timeout: None,
        }
    }

    pub fn cwd(mut self, cwd: &'a Path) -> Self {
        self.cwd = Some(cwd);
        self
    }

    pub fn env(mut self, env: &'a [(String, String)]) -> Self {
        self.env = env;
        self
    }

    pub fn timeout(mut self, limit: Duration) -> Self {
        self.timeout = Some(limit);
        self
    }
}

impl Docker {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
        }
    }

    /// Команда с именем известной программы: docker из PATH.
    pub fn from_path() -> Self {
        Self::new("docker")
    }

    pub async fn run(&self, invocation: Invocation<'_>) -> Result<CommandOutput, CtlError> {
        let mut command = Command::new(&self.program);
        command
            .args(invocation.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = invocation.cwd {
            command.current_dir(cwd);
        }
        command.envs(
            invocation
                .env
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
        let child = command.spawn()?;
        // Любой вызов ограничен: зависший CLI не должен держать блокировку обновления.
        let limit = invocation.timeout.unwrap_or(DEFAULT_TIMEOUT);
        let output = match timeout(limit, child.wait_with_output()).await {
            Ok(output) => output?,
            // Дочерний процесс убивает drop с kill_on_drop; контейнеры он не трогает.
            Err(_) => {
                return Err(CtlError::CommandTimeout {
                    program: invocation.args.first().copied().unwrap_or("docker").into(),
                });
            }
        };
        Ok(CommandOutput {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    pub async fn info(&self) -> Result<Info, CtlError> {
        let output = self
            .run(Invocation::args(&["info", "--format", "{{json .}}"]))
            .await?;
        parse(&output, "docker info")
    }

    pub async fn version(&self) -> Result<VersionInfo, CtlError> {
        let output = self
            .run(Invocation::args(&["version", "--format", "{{json .}}"]))
            .await?;
        parse(&output, "docker version")
    }

    pub async fn inspect(&self, target: &str) -> Result<Vec<Container>, CtlError> {
        let output = self
            .run(Invocation::args(&[
                "inspect",
                "--type",
                "container",
                target,
            ]))
            .await?;
        parse(&output, "docker inspect")
    }

    /// `None` — контейнера нет; ошибка — демон недоступен или ответ не разобран.
    /// Разница важна: пропавший helper после `up -d` делает прогон неопределённым.
    pub async fn inspect_state(&self, target: &str) -> Result<Option<Container>, CtlError> {
        let output = self
            .run(Invocation::args(&[
                "inspect",
                "--type",
                "container",
                target,
            ]))
            .await?;
        if output.succeeded() {
            let mut containers: Vec<Container> = serde_json::from_str(&output.stdout)
                .map_err(|err| CtlError::Other(format!("docker_output: docker inspect: {err}")))?;
            return Ok(containers.pop());
        }
        let stderr = output.stderr.to_ascii_lowercase();
        if stderr.contains("no such object") || stderr.contains("no such container") {
            Ok(None)
        } else {
            Err(command_error("docker inspect", &output))
        }
    }

    pub async fn inspect_many(&self, ids: &[String]) -> Result<Vec<Container>, CtlError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut args = vec!["inspect", "--type", "container"];
        args.extend(ids.iter().map(String::as_str));
        let output = self.run(Invocation::args(&args)).await?;
        parse(&output, "docker inspect")
    }

    /// Контейнеры проекта по метке compose; `all` включает остановленные.
    pub async fn project_ids(&self, project: &str, all: bool) -> Result<Vec<String>, CtlError> {
        let filter = format!("label=com.docker.compose.project={project}");
        let mut args = vec!["ps"];
        if all {
            args.push("-a");
        }
        args.extend(["--filter", filter.as_str(), "--format", "{{.ID}}"]);
        let output = self.run(Invocation::args(&args)).await?;
        if !output.succeeded() {
            return Err(command_error("docker ps", &output));
        }
        Ok(output
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// id контейнеров с меткой: по ней helper узнаёт только свои контейнеры.
    pub async fn containers_by_label(&self, label: &str) -> Result<Vec<String>, CtlError> {
        let filter = format!("label={label}");
        let output = self
            .run(Invocation::args(&[
                "ps", "-a", "--filter", &filter, "--format", "{{.ID}}",
            ]))
            .await?;
        if !output.succeeded() {
            return Err(command_error("docker ps", &output));
        }
        Ok(output
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    pub async fn container_names(&self, name_filter: &str) -> Result<Vec<String>, CtlError> {
        let filter = format!("name={name_filter}");
        let output = self
            .run(Invocation::args(&[
                "ps",
                "-a",
                "--filter",
                &filter,
                "--format",
                "{{.Names}}",
            ]))
            .await?;
        if !output.succeeded() {
            return Err(command_error("docker ps", &output));
        }
        Ok(output
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    pub async fn volume_mountpoint(&self, name: &str) -> Result<String, CtlError> {
        let output = self
            .run(Invocation::args(&[
                "volume",
                "inspect",
                name,
                "--format",
                "{{.Mountpoint}}",
            ]))
            .await?;
        if !output.succeeded() {
            return Err(command_error("docker volume inspect", &output));
        }
        let path = output.stdout_text();
        if path.is_empty() {
            return Err(CtlError::Other(
                "docker_output: empty volume mountpoint".into(),
            ));
        }
        Ok(path.to_owned())
    }

    /// Суммарный размер образа по манифесту реестра для linux/amd64. Индекс
    /// платформ разрешается до манифеста целевой платформы; `None` — измерить нельзя.
    pub async fn image_size(&self, image: &str) -> Option<u64> {
        let mut reference = image.to_owned();
        for _ in 0..3 {
            let output = self
                .run(Invocation::args(&["manifest", "inspect", &reference]))
                .await
                .ok()?;
            if !output.succeeded() {
                return None;
            }
            let value: serde_json::Value = serde_json::from_str(&output.stdout).ok()?;
            if let Some(layers) = value.get("layers").and_then(serde_json::Value::as_array) {
                let mut total = value
                    .get("config")
                    .and_then(|config| config.get("size"))
                    .and_then(serde_json::Value::as_u64)?;
                for layer in layers {
                    total += layer.get("size")?.as_u64()?;
                }
                return Some(total);
            }
            let entry = value
                .get("manifests")?
                .as_array()?
                .iter()
                .find(|manifest| {
                    let Some(platform) = manifest.get("platform") else {
                        return false;
                    };
                    platform.get("os").and_then(serde_json::Value::as_str) == Some("linux")
                        && matches!(
                            platform
                                .get("architecture")
                                .and_then(serde_json::Value::as_str),
                            Some("amd64" | "x86_64")
                        )
                })?;
            let digest = entry.get("digest")?.as_str()?;
            let repository = strip_image_tag(image.split('@').next().unwrap_or(image));
            reference = format!("{repository}@{digest}");
        }
        None
    }

    /// Размер уже скачанного образа; `None`, если его нет локально.
    pub async fn local_image_size(&self, image: &str) -> Option<u64> {
        let output = self
            .run(Invocation::args(&[
                "image",
                "inspect",
                image,
                "--format",
                "{{.Size}}",
            ]))
            .await
            .ok()?;
        output
            .succeeded()
            .then(|| output.stdout_text().parse().ok())?
    }

    pub async fn images(&self) -> Result<Vec<Image>, CtlError> {
        let output = self
            .run(Invocation::args(&[
                "images",
                "--digests",
                "--format",
                "{{json .}}",
            ]))
            .await?;
        if !output.succeeded() {
            return Err(command_error("docker images", &output));
        }
        let mut images = Vec::new();
        for line in output.stdout.lines().filter(|line| !line.trim().is_empty()) {
            images.push(
                serde_json::from_str::<Image>(line).map_err(|err| {
                    CtlError::Other(format!("docker_output: docker images: {err}"))
                })?,
            );
        }
        Ok(images)
    }

    pub async fn logs_tail(&self, id: &str, lines: u32) -> Result<String, CtlError> {
        let count = lines.to_string();
        let output = self
            .run(Invocation::args(&["logs", "--tail", &count, id]))
            .await?;
        // Логи могут быть в stderr или stdout в зависимости от версии CLI.
        Ok(format!("{}{}", output.stdout, output.stderr))
    }
}

fn parse<T: DeserializeOwned>(output: &CommandOutput, what: &str) -> Result<T, CtlError> {
    if !output.succeeded() {
        return Err(command_error(what, output));
    }
    serde_json::from_str(&output.stdout)
        .map_err(|err| CtlError::Other(format!("docker_output: {what}: {err}")))
}

fn command_error(what: &str, output: &CommandOutput) -> CtlError {
    // stderr не пересказывается: в нём может оказаться значение переменной окружения.
    CtlError::CommandFailed {
        program: format!("{what} (status {})", output.status),
        status: output.status,
    }
}

/// Стек compose в том виде, в каком его запустил владелец.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compose {
    pub project: String,
    pub workdir: PathBuf,
    pub files: Vec<PathBuf>,
    pub env_file: Option<PathBuf>,
    /// Домашний каталог хоста: compose раскрывает `~` в путях томов по `HOME`.
    pub home: Option<PathBuf>,
}

impl Compose {
    pub fn args(&self, tail: &[&str]) -> Vec<String> {
        let mut args = vec!["compose".to_owned(), "-p".into(), self.project.clone()];
        for file in &self.files {
            args.push("-f".into());
            args.push(file.display().to_string());
        }
        if let Some(env_file) = &self.env_file {
            args.push("--env-file".into());
            args.push(env_file.display().to_string());
        }
        args.extend(tail.iter().map(|part| (*part).to_owned()));
        args
    }

    pub fn environment(&self) -> Vec<(String, String)> {
        let mut env = vec![("COMPOSE_PROJECT_NAME".to_owned(), self.project.clone())];
        if let Some(home) = &self.home {
            env.push(("HOME".to_owned(), home.display().to_string()));
        }
        env
    }

    pub async fn run(
        &self,
        docker: &Docker,
        tail: &[&str],
        limit: Option<Duration>,
    ) -> Result<CommandOutput, CtlError> {
        let args = self.args(tail);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let env = self.environment();
        let mut invocation = Invocation::args(&refs).cwd(&self.workdir).env(&env);
        if let Some(limit) = limit {
            invocation = invocation.timeout(limit);
        }
        docker.run(invocation).await
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Info {
    #[serde(default)]
    pub docker_root_dir: String,
    #[serde(default)]
    pub security_options: Vec<String>,
    #[serde(default)]
    pub operating_system: String,
    #[serde(rename = "OSType", default)]
    pub os_type: String,
    #[serde(default)]
    pub server_version: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub architecture: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct VersionInfo {
    #[serde(default)]
    pub client: ClientVersion,
    #[serde(default)]
    pub server: ServerVersion,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ClientVersion {
    #[serde(default)]
    pub api_version: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ServerVersion {
    #[serde(default)]
    pub api_version: String,
    #[serde(rename = "MinAPIVersion", default)]
    pub min_api_version: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Container {
    #[serde(rename = "Id", default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub config: ContainerConfig,
    #[serde(default)]
    pub state: ContainerState,
    #[serde(default)]
    pub mounts: Vec<Mount>,
    #[serde(default)]
    pub host_config: HostConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ContainerConfig {
    #[serde(default)]
    pub image: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub env: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ContainerState {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub exit_code: i64,
    #[serde(default)]
    pub started_at: String,
    #[serde(default)]
    pub health: Option<Health>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Health {
    #[serde(default)]
    pub status: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Mount {
    #[serde(rename = "Type", default)]
    pub kind: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub destination: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct HostConfig {
    #[serde(default)]
    pub port_bindings: BTreeMap<String, Option<Vec<PortBinding>>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct PortBinding {
    #[serde(default)]
    pub host_ip: String,
    #[serde(default)]
    pub host_port: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Image {
    #[serde(default)]
    pub repository: String,
    #[serde(default)]
    pub tag: String,
    /// `sha256:…` у образа, закреплённого по digest; его тег тогда `<none>`.
    #[serde(default)]
    pub digest: String,
    #[serde(rename = "ID", default)]
    pub id: String,
}

/// Состояние сервиса из `docker compose ps --format json`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ComposeService {
    #[serde(rename = "ID", default)]
    pub id: String,
    #[serde(default)]
    pub service: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub health: String,
    #[serde(rename = "ExitCode", default)]
    pub exit_code: i64,
}

/// `compose ps --format json` печатает либо массив, либо по объекту в строке.
fn strip_image_tag(repository: &str) -> &str {
    match repository.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => repo,
        _ => repository,
    }
}

pub fn parse_compose_ps(text: &str) -> Result<Vec<ComposeService>, CtlError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if let Ok(list) = serde_json::from_str::<Vec<ComposeService>>(trimmed) {
        return Ok(list);
    }
    let mut services = Vec::new();
    for line in trimmed.lines().filter(|line| !line.trim().is_empty()) {
        services.push(
            serde_json::from_str::<ComposeService>(line).map_err(|err| {
                CtlError::Other(format!("docker_output: docker compose ps: {err}"))
            })?,
        );
    }
    Ok(services)
}
