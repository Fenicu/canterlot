use std::{fmt, net::IpAddr, path::PathBuf, str::FromStr};

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::error::CtlError;

/// Версия релиза: ровно три десятичных числа в канонической записи, без префикса и приставок.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
pub struct Version(String);

/// Часть номера каноническая: до шести цифр и без ведущего нуля, если это не сам «0».
/// Одна версия — одна запись: иначе «1.02.3» и «1.2.3» считались бы разными тегами.
fn canonical_part(part: &str) -> bool {
    !part.is_empty()
        && part.len() <= 6
        && part.bytes().all(|b| b.is_ascii_digit())
        && (part.len() == 1 || !part.starts_with('0'))
}

impl Version {
    pub fn parse(text: &str) -> Result<Self, CtlError> {
        // Свой разбор вместо semver: выпуск не имеет приставок и собирается только из трёх чисел.
        let mut parts = text.split('.');
        let numbers = [
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        ];
        let valid = parts.next().is_none() && numbers.iter().all(|p| canonical_part(p));
        if !valid {
            return Err(CtlError::BadVersion(text.into()));
        }
        Ok(Self(text.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Числовой порядок версий: строковый ставил бы 1.10.0 раньше 1.9.0.
    pub fn key(&self) -> (u64, u64, u64) {
        let mut parts = self
            .0
            .split('.')
            .map(|p| p.parse::<u64>().unwrap_or(u64::MAX));
        (
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        )
    }
}

impl FromStr for Version {
    type Err = CtlError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum TlsMode {
    Acme,
    External,
    SelfSigned,
}

/// Режим TLS одноразового образа web; имена совпадают с `CANTERLOT_TLS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum AioTls {
    Off,
    Acme,
    Internal,
}

#[derive(Debug, Parser)]
#[command(name = "canterlot", disable_version_flag = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

impl Cli {
    pub fn command(&self) -> Command {
        self.command.clone().unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Subcommand)]
pub enum Command {
    Install(InstallArgs),
    Join(JoinArgs),
    /// Перенести нативную установку хаба в раскладку установщика.
    Adopt(AdoptArgs),
    Update(UpdateArgs),
    Uninstall(UninstallArgs),
    Status(StatusArgs),
    #[command(subcommand)]
    Tls(TlsCommand),
    /// Служебные команды образа updater: сокет для хаба и одноразовый helper.
    #[command(subcommand)]
    Updater(UpdaterCommand),
    HostAgent,
    /// Служебная команда сборки образа web: печатает Caddyfile режима в stdout.
    #[command(name = "aio-caddyfile", hide = true)]
    AioCaddyfile(AioCaddyfileArgs),
}

impl Default for Command {
    fn default() -> Self {
        Self::Install(InstallArgs::default())
    }
}

#[derive(Debug, Args, Clone, PartialEq, Default)]
pub struct InstallArgs {
    #[arg(long)]
    pub hub_only: bool,
    #[arg(long)]
    pub worker_user: Option<String>,
    #[arg(long, value_enum)]
    pub tls: Option<TlsMode>,
    #[arg(long)]
    pub domain: Option<String>,
    #[arg(long)]
    pub origin: Option<String>,
    #[arg(long)]
    pub front_ip: Option<IpAddr>,
    #[arg(long)]
    pub grpc_endpoint: Option<String>,
    #[arg(long)]
    pub owner_login: Option<String>,
    #[arg(long)]
    pub yes: bool,
    #[arg(long)]
    pub version: Option<Version>,
    /// Каталог уже скачанного выпуска: сеть не используется, версия берётся из каталога.
    #[arg(long, conflicts_with = "version")]
    pub from_dir: Option<PathBuf>,
}

#[derive(Debug, Args, Clone, PartialEq)]
pub struct AioCaddyfileArgs {
    #[arg(long, value_enum)]
    pub mode: AioTls,
    /// Файл CSP выпуска (`canterlot-csp-X.txt`): пример домена заменяется адресом сайта.
    #[arg(long)]
    pub csp_file: PathBuf,
}

#[derive(Debug, Args, Clone, PartialEq)]
pub struct JoinArgs {
    #[arg(long)]
    pub hub: String,
    #[arg(long)]
    pub pin: String,
    #[arg(long)]
    pub code: Option<String>,
    #[arg(long)]
    pub replace: bool,
    #[arg(long)]
    pub version: Option<Version>,
    /// Каталог уже скачанного выпуска: сеть не используется, версия берётся из каталога.
    #[arg(long, conflicts_with = "version")]
    pub from_dir: Option<PathBuf>,
}

/// Фазы `canterlot adopt`. Аргумент необязателен: без него выполняются подготовка и окно
/// (до точки фиксации), а `admit`/`abort` остаются отдельными решениями владельца.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default, Serialize, Deserialize)]
pub enum AdoptPhase {
    /// Подготовка и окно до точки фиксации: нативный хаб остаётся единственным живым.
    #[default]
    Run,
    /// Только подготовка: ничего нативного не останавливается.
    Prepare,
    /// Окно: ограждение, остановка нативного хаба, дамп, перенос базы и проверки.
    Switch,
    /// Точка фиксации: снять обслуживание, опубликовать gRPC, погасить нативные юниты.
    Admit,
    /// Вернуть нативную установку; только до admit.
    Abort,
    /// Что записано в текущей операции переноса.
    Status,
}

#[derive(Debug, Args, Clone, PartialEq, Default)]
pub struct AdoptArgs {
    #[arg(value_enum, default_value_t = AdoptPhase::Run)]
    pub phase: AdoptPhase,
    /// Выпуск, который ставится в compose; по умолчанию версия нативного хаба.
    #[arg(long)]
    pub version: Option<Version>,
    /// Каталог уже скачанного выпуска: сеть не используется, версия берётся из каталога.
    #[arg(long, conflicts_with = "version")]
    pub from_dir: Option<PathBuf>,
    /// Каталог со старыми сборками PWA с прежнего веб-хоста: их чанки переживут переключение.
    #[arg(long)]
    pub previous_web: Option<PathBuf>,
    /// Точка gRPC, если нативный `grpc_listen` слушает все адреса.
    #[arg(long)]
    pub grpc_endpoint: Option<String>,
}

#[derive(Debug, Args, Clone, PartialEq, Default)]
pub struct UpdateArgs {
    #[arg(long)]
    pub version: Option<Version>,
    #[arg(long)]
    pub from_dir: Option<PathBuf>,
    #[arg(long)]
    pub force: bool,
    /// Скрытый флаг цепочки на хосте хаба: воркер ждёт, пока увидит новую версию хаба.
    #[arg(long, hide = true)]
    pub hub_chain: bool,
}

#[derive(Debug, Args, Clone, PartialEq, Default)]
pub struct UninstallArgs {
    #[arg(long)]
    pub purge: bool,
    #[arg(long)]
    pub force: bool,
    /// Подтверждение уже дал вызвавший uninstall хоста: воркеру спрашивать не нужно.
    #[arg(long, hide = true)]
    pub purge_confirmed: bool,
    /// Удаление воркера идёт из uninstall хоста хаба: отзывать машину некуда.
    #[arg(long, hide = true)]
    pub hub_host: bool,
}

#[derive(Debug, Args, Clone, PartialEq, Default)]
pub struct StatusArgs {
    /// Отчёт одним JSON-объектом вместо текста.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Subcommand, Clone, PartialEq)]
pub enum UpdaterCommand {
    /// Слушать unix-сокет хаба и обновлять установку по его запросу.
    Serve(ServeArgs),
    /// Пересоздать стек из проверенного выпуска; запускается как отдельный контейнер.
    Helper(HelperArgs),
}

#[derive(Debug, Args, Clone, PartialEq, Default)]
pub struct ServeArgs {
    /// Каталог состояния прогона (в образе `/state`).
    #[arg(long)]
    pub state: Option<PathBuf>,
    /// Каталог установки, смонтированный только на чтение (в образе `/install`).
    #[arg(long)]
    pub install: Option<PathBuf>,
    /// Каталог сокета (в образе `/run/updater`).
    #[arg(long)]
    pub run_dir: Option<PathBuf>,
}

/// argv заморожен: старый `serve` запускает новый helper.
#[derive(Debug, Args, Clone, PartialEq)]
pub struct HelperArgs {
    #[arg(long)]
    pub schema: u32,
    #[arg(long)]
    pub run: String,
    #[arg(long)]
    pub state: PathBuf,
    #[arg(long)]
    pub project: String,
    #[arg(long)]
    pub workdir: PathBuf,
    /// Файлы выпуска из метки compose, через `:` (в путях двоеточий не бывает).
    #[arg(long, value_delimiter = ':', required = true)]
    pub config_files: Vec<PathBuf>,
    #[arg(long)]
    pub env_file: Option<PathBuf>,
}

#[derive(Debug, Subcommand, Clone, PartialEq)]
pub enum TlsCommand {
    #[command(name = "add-name")]
    AddName { name: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grammar_matches_spec() {
        let cli = Cli::try_parse_from([
            "canterlot",
            "join",
            "--hub",
            "hub.example.internal:7443",
            "--pin",
            "sha256:ab",
            "--code",
            "-",
        ])
        .unwrap();
        assert_eq!(
            cli.command(),
            Command::Join(JoinArgs {
                hub: "hub.example.internal:7443".into(),
                pin: "sha256:ab".into(),
                code: Some("-".into()),
                replace: false,
                version: None,
                from_dir: None,
            })
        );

        assert!(Cli::try_parse_from(["canterlot", "status", "--unknown"]).is_err());

        let install = Cli::try_parse_from([
            "canterlot",
            "install",
            "--worker-user",
            "workstation",
            "--tls",
            "self-signed",
        ])
        .unwrap();
        match install.command() {
            Command::Install(args) => {
                assert_eq!(args.worker_user.as_deref(), Some("workstation"));
                assert_eq!(args.tls, Some(TlsMode::SelfSigned));
            }
            other => panic!("expected install, got {other:?}"),
        }

        let update =
            Cli::try_parse_from(["canterlot", "update", "--from-dir", "/srv/releases"]).unwrap();
        match update.command() {
            Command::Update(args) => {
                assert_eq!(args.from_dir, Some(PathBuf::from("/srv/releases")));
            }
            other => panic!("expected update, got {other:?}"),
        }

        assert_eq!(
            Cli::try_parse_from(["canterlot"]).unwrap().command(),
            Command::Install(InstallArgs::default())
        );
        assert_eq!(
            Cli::try_parse_from(["canterlot", "tls", "add-name", "hub.example.internal"])
                .unwrap()
                .command(),
            Command::Tls(TlsCommand::AddName {
                name: "hub.example.internal".into()
            })
        );

        // `canterlot adopt` без фазы — подготовка и окно; фазы разбираются словами.
        assert_eq!(
            Cli::try_parse_from(["canterlot", "adopt"])
                .unwrap()
                .command(),
            Command::Adopt(AdoptArgs::default())
        );
        {
            use crate::cli::AdoptPhase;
            assert_eq!(AdoptArgs::default().phase, AdoptPhase::Run);
            let adopt = Cli::try_parse_from([
                "canterlot",
                "adopt",
                "switch",
                "--previous-web",
                "/srv/old-web",
            ])
            .unwrap();
            match adopt.command() {
                Command::Adopt(args) => {
                    assert_eq!(args.phase, AdoptPhase::Switch);
                    assert_eq!(args.previous_web, Some(PathBuf::from("/srv/old-web")));
                }
                other => panic!("expected adopt, got {other:?}"),
            }
            assert!(Cli::try_parse_from(["canterlot", "adopt", "later"]).is_err());
        }

        // Служебная команда сборки образа web не показывается в помощи, но разбирается.
        assert_eq!(
            Cli::try_parse_from([
                "canterlot",
                "aio-caddyfile",
                "--mode",
                "internal",
                "--csp-file",
                "/srv/csp.txt",
            ])
            .unwrap()
            .command(),
            Command::AioCaddyfile(AioCaddyfileArgs {
                mode: AioTls::Internal,
                csp_file: PathBuf::from("/srv/csp.txt"),
            })
        );
    }

    #[test]
    fn install_and_join_accept_from_dir_and_conflict_with_version() {
        let install =
            Cli::try_parse_from(["canterlot", "install", "--from-dir", "/srv/releases"]).unwrap();
        match install.command() {
            Command::Install(args) => {
                assert_eq!(args.from_dir, Some(PathBuf::from("/srv/releases")));
            }
            other => panic!("expected install, got {other:?}"),
        }
        assert!(
            Cli::try_parse_from([
                "canterlot",
                "install",
                "--from-dir",
                "/srv/releases",
                "--version",
                "1.2.3",
            ])
            .is_err()
        );

        let join = Cli::try_parse_from([
            "canterlot",
            "join",
            "--hub",
            "hub.example.internal:7443",
            "--pin",
            "sha256:ab",
            "--from-dir",
            "/srv/releases",
        ])
        .unwrap();
        match join.command() {
            Command::Join(args) => {
                assert_eq!(args.from_dir, Some(PathBuf::from("/srv/releases")));
            }
            other => panic!("expected join, got {other:?}"),
        }
        assert!(
            Cli::try_parse_from([
                "canterlot",
                "join",
                "--hub",
                "hub.example.internal:7443",
                "--pin",
                "sha256:ab",
                "--from-dir",
                "/srv/releases",
                "--version",
                "1.2.3",
            ])
            .is_err()
        );
    }

    #[test]
    fn updater_helper_grammar_is_frozen() {
        let cli = Cli::try_parse_from([
            "canterlot",
            "updater",
            "helper",
            "--schema",
            "1",
            "--run",
            "run-1",
            "--state",
            "/state",
            "--project",
            "canterlot-aio",
            "--workdir",
            "/srv/canterlot",
            "--config-files",
            "/srv/canterlot/compose.yaml:/srv/canterlot/compose.updater.yaml",
            "--env-file",
            "/srv/canterlot/.env",
        ])
        .unwrap();
        assert_eq!(
            cli.command(),
            Command::Updater(UpdaterCommand::Helper(HelperArgs {
                schema: 1,
                run: "run-1".into(),
                state: PathBuf::from("/state"),
                project: "canterlot-aio".into(),
                workdir: PathBuf::from("/srv/canterlot"),
                config_files: vec![
                    PathBuf::from("/srv/canterlot/compose.yaml"),
                    PathBuf::from("/srv/canterlot/compose.updater.yaml"),
                ],
                env_file: Some(PathBuf::from("/srv/canterlot/.env")),
            }))
        );
        assert_eq!(
            Cli::try_parse_from(["canterlot", "updater", "serve"])
                .unwrap()
                .command(),
            Command::Updater(UpdaterCommand::Serve(ServeArgs::default()))
        );
    }

    #[test]
    fn version_rejects_prerelease_and_v_prefix() {
        assert!(Version::parse("1.2.3-alpha.1").is_err());
        assert!(Version::parse("v1.2.3").is_err());
        assert!(Version::parse("1.2").is_err());
        assert!(Version::parse("1.2.3.4").is_err());
        assert!(Version::parse("1.2.x").is_err());
        assert!(Version::parse("1.2.3").is_ok());
        assert!(Cli::try_parse_from(["canterlot", "update", "--version", "1.2.3-rc1"]).is_err());
    }

    #[test]
    fn version_rejects_leading_zero() {
        // Каноническая запись одна: «0», а не «00» или «01».
        assert!(Version::parse("1.02.3").is_err());
        assert!(Version::parse("01.2.3").is_err());
        assert!(Version::parse("1.2.03").is_err());
        assert!(Version::parse("00.2.3").is_err());
        assert!(Version::parse("0.2.3").is_ok());
        assert!(Version::parse("0.0.0").is_ok());
    }

    #[test]
    fn version_rejects_long_parts() {
        assert!(Version::parse("123456.2.3").is_ok());
        assert!(Version::parse("1234567.2.3").is_err());
        assert!(Version::parse("1.1234567.3").is_err());
        assert!(Version::parse("1.2.1234567").is_err());
    }
}
