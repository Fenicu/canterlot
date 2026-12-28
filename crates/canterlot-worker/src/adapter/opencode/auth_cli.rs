//! `canterlot-worker opencode auth …`: вход OpenCode в базу воркера.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::ExitCode,
};

use crate::{
    adapter::opencode::process::{self, DataLayout, LayoutError},
    config::{self, OpenCodeConfig},
};

/// Метка смены входа: по ней каталог воркера замечает новый вход без перезапуска.
pub const STAMP: &str = "credentials.changed";

/// Путь метки для конфигурации и каталога данных воркера: его же смотрит повторная проба.
pub fn stamp_path(cfg: &OpenCodeConfig, data_dir: &Path) -> PathBuf {
    DataLayout::for_worker(cfg, data_dir).root().join(STAMP)
}

/// Каталог данных должен принадлежать тому, кто входит: `sudo` завёл бы там файлы от
/// root, и OpenCode воркера потом не открыл бы свою базу. Нет каталога — заводить его
/// будет этот же пользователь, вреда нет.
pub fn check_owner(data_dir: &Path, effective_uid: u32) -> Result<(), AuthError> {
    use std::os::unix::fs::MetadataExt as _;
    let owner = match std::fs::metadata(data_dir) {
        Ok(metadata) => metadata.uid(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(AuthError::DataRoot(error)),
    };
    if owner == effective_uid {
        Ok(())
    } else {
        Err(AuthError::WrongUser {
            path: data_dir.to_owned(),
            owner,
        })
    }
}

#[derive(Debug)]
pub enum AuthError {
    /// Ни `--config`, ни `CANTERLOT_WORKER_CONFIG`.
    NoConfig,
    MissingConfigValue,
    Config(config::ConfigError),
    /// Таблицы `[opencode]` нет: входить некуда и незачем.
    NotConfigured,
    /// База легла бы в данные OpenCode владельца.
    Refused,
    /// Каталог данных принадлежит другому пользователю: `sudo` завёл бы там чужие файлы.
    WrongUser {
        path: PathBuf,
        owner: u32,
    },
    DataRoot(std::io::Error),
    Spawn(std::io::Error),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoConfig => write!(
                f,
                "no worker config: pass --config <PATH> or set CANTERLOT_WORKER_CONFIG"
            ),
            Self::MissingConfigValue => write!(f, "--config needs a path"),
            Self::Config(error) => write!(f, "worker config: {error}"),
            Self::NotConfigured => write!(
                f,
                "OpenCode is not configured: add an [opencode] section to the worker config"
            ),
            Self::Refused => write!(
                f,
                "refusing the OpenCode data root: it overlaps the OpenCode data of the owner"
            ),
            Self::WrongUser { path, owner } => write!(
                f,
                "the worker data directory {} belongs to uid {owner}; run as that user, not via sudo",
                path.display()
            ),
            Self::DataRoot(error) => write!(f, "prepare the OpenCode data root: {error}"),
            Self::Spawn(error) => write!(f, "run opencode: {error}"),
        }
    }
}

/// Готовая команда входа: то, что тесты сверяют без запуска OpenCode.
pub struct Prepared {
    pub executable: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    /// Метка, которую надо обновить после успешного выхода.
    pub stamp: Option<PathBuf>,
}

/// Аргументы OpenCode: `--standalone` обязателен, иначе команда уходит фоновой службе,
/// а она пишет не в нашу базу.
pub fn opencode_args(argv: &[String]) -> Vec<OsString> {
    let mut args: Vec<OsString> = argv.iter().map(OsString::from).collect();
    if !args.iter().any(|arg| arg == "--standalone") {
        args.push("--standalone".into());
    }
    args
}

/// `list` и `ls` только читают: вход от них не меняется, метка не нужна.
pub fn writes_stamp(argv: &[String]) -> bool {
    !matches!(argv.first().map(String::as_str), Some("list" | "ls"))
}

/// Достаёт `--config` из хвоста: документация ставит его и после `login`, а остальной
/// хвост уходит в OpenCode как есть. Явный `--config` сильнее значения из окружения.
pub fn take_config(argv: Vec<String>) -> Result<(Option<PathBuf>, Vec<String>), AuthError> {
    let mut rest = Vec::with_capacity(argv.len());
    let mut config = None;
    let mut iter = argv.into_iter();
    while let Some(arg) = iter.next() {
        if let Some(value) = arg.strip_prefix("--config=") {
            config = Some(PathBuf::from(value));
        } else if arg == "--config" {
            let value = iter.next().ok_or(AuthError::MissingConfigValue)?;
            config = Some(PathBuf::from(value));
        } else {
            rest.push(arg);
        }
    }
    Ok((config, rest))
}

/// Каталоги и окружение те же, что у сервера: правила окружения не дублируются.
pub fn prepare(
    cfg: &OpenCodeConfig,
    data_dir: &Path,
    argv: &[String],
) -> Result<Prepared, AuthError> {
    let layout = DataLayout::for_worker(cfg, data_dir);
    let parent: Vec<_> = std::env::vars_os().collect();
    let env =
        process::prepare_layout(cfg, &layout, &layout.tmp(), parent).map_err(
            |error| match error {
                LayoutError::Refused => AuthError::Refused,
                LayoutError::Io(error) => AuthError::DataRoot(error),
            },
        )?;
    Ok(Prepared {
        executable: cfg.executable.clone(),
        args: opencode_args(argv),
        env,
        stamp: writes_stamp(argv).then(|| layout.root().join(STAMP)),
    })
}

/// Точка входа подкоманды: `--config` из clap/окружения и хвост, ушедший в OpenCode.
pub fn run(config: Option<PathBuf>, argv: Vec<String>) -> ExitCode {
    match auth(config, argv) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("opencode auth: {error}");
            ExitCode::FAILURE
        }
    }
}

fn auth(config: Option<PathBuf>, argv: Vec<String>) -> Result<u8, AuthError> {
    let (explicit, argv) = take_config(argv)?;
    let path = explicit.or(config).ok_or(AuthError::NoConfig)?;
    let config = config::load(&path).map_err(AuthError::Config)?;
    check_owner(&config.data_dir, rustix::process::geteuid().as_raw())?;
    let opencode = config.opencode.as_ref().ok_or(AuthError::NotConfigured)?;
    let prepared = prepare(opencode, &config.data_dir, &argv)?;
    // Закрываем промежуток между выходом auth и фиксацией метки смены входа.
    let _admission = super::database::Startup::new(
        &DataLayout::for_worker(opencode, &config.data_dir).data_home(),
        super::database::Access::Ordinary,
    )
    .map_err(AuthError::Spawn)?;
    let mut cmd = std::process::Command::new(&prepared.executable);
    cmd.arg("auth")
        .args(&prepared.args)
        // stdin, stdout и stderr наследуются: `login` спрашивает ответы у человека.
        .env_clear()
        .envs(prepared.env.iter().map(|(key, value)| (key, value)));
    let mut child = super::database::spawn(
        &prepared.env,
        Some(super::database::Access::Ordinary),
        || cmd.spawn(),
        |child| Some(child.id()),
    )
    .map_err(AuthError::Spawn)?;
    let status = child.wait().map_err(AuthError::Spawn)?;
    let code = status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(1);
    if status.success()
        && let Some(stamp) = prepared.stamp
        && let Err(error) = write_stamp(&stamp)
    {
        // Вход состоялся: сбой метки не должен выглядеть как его провал.
        eprintln!(
            "opencode auth: signed in, but the catalog marker {} was not written: {error}",
            stamp.display()
        );
    }
    Ok(code)
}

/// Содержимое уникально: повторный вход в ту же секунду — тоже смена метки. Проба
/// сравнивает метаданные файла, а запуск процесса — содержимое.
pub fn write_stamp(path: &Path) -> std::io::Result<()> {
    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    std::fs::write(path, format!("{now} {}\n", uuid::Uuid::now_v7()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(args: &[OsString]) -> Vec<String> {
        args.iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn standalone_is_appended_once() {
        assert_eq!(
            text(&opencode_args(&["login".to_owned()])),
            ["login", "--standalone"]
        );
        assert_eq!(
            text(&opencode_args(&[
                "logout".to_owned(),
                "--standalone".to_owned()
            ])),
            ["logout", "--standalone"]
        );
    }

    #[test]
    fn arguments_pass_through_in_order() {
        let argv = ["login".to_owned(), "--provider".to_owned(), "x".to_owned()];
        assert_eq!(
            text(&opencode_args(&argv)),
            ["login", "--provider", "x", "--standalone"]
        );
    }

    #[test]
    fn only_commands_that_change_sign_in_write_the_stamp() {
        assert!(writes_stamp(&["login".to_owned()]));
        assert!(writes_stamp(&["logout".to_owned()]));
        assert!(!writes_stamp(&["list".to_owned()]));
        assert!(!writes_stamp(&["ls".to_owned()]));
    }

    #[test]
    fn config_after_the_command_is_taken_out_of_the_passthrough() {
        let (config, argv) = take_config(vec![
            "login".to_owned(),
            "--config".to_owned(),
            "/srv/worker.toml".to_owned(),
        ])
        .unwrap();
        assert_eq!(config, Some(PathBuf::from("/srv/worker.toml")));
        assert_eq!(argv, ["login"]);

        let (config, argv) = take_config(vec![
            "--config=/srv/worker.toml".to_owned(),
            "list".to_owned(),
        ])
        .unwrap();
        assert_eq!(config, Some(PathBuf::from("/srv/worker.toml")));
        assert_eq!(argv, ["list"]);

        assert!(take_config(vec!["login".to_owned(), "--config".to_owned()]).is_err());
    }

    /// Вход от чужого пользователя завёл бы в каталоге данных файлы, которые воркер
    /// не откроет; uid сверяется до создания каталогов.
    #[test]
    fn only_the_owner_of_the_data_dir_may_sign_in() {
        use std::os::unix::fs::MetadataExt as _;
        let root = tempfile::TempDir::new().unwrap();
        let data_dir = root.path().join("store");
        assert!(
            check_owner(&data_dir, 0).is_ok(),
            "a missing directory will be created by this user"
        );

        std::fs::create_dir(&data_dir).unwrap();
        let owner = std::fs::metadata(&data_dir).unwrap().uid();
        assert!(check_owner(&data_dir, owner).is_ok());
        let error = check_owner(&data_dir, owner.wrapping_add(1)).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains(&owner.to_string()) && message.contains("not via sudo"),
            "the error must name the owner and the fix: {message}"
        );
    }

    #[test]
    fn the_stamp_sits_in_the_layout_root() {
        let root = tempfile::TempDir::new().unwrap();
        let data_dir = root.path().join("store");
        let cfg = OpenCodeConfig::default();
        assert_eq!(
            stamp_path(&cfg, &data_dir),
            data_dir.join("opencode").join(STAMP)
        );
        let cfg = OpenCodeConfig {
            data_root: Some(root.path().join("elsewhere")),
            ..Default::default()
        };
        assert_eq!(
            stamp_path(&cfg, &data_dir),
            root.path().join("elsewhere").join(STAMP)
        );
    }

    #[test]
    fn env_points_into_the_layout_including_a_data_root_override() {
        let root = tempfile::TempDir::new().unwrap();
        let data_dir = root.path().join("store");
        let cfg = OpenCodeConfig::default();
        let prepared = prepare(&cfg, &data_dir, &["login".to_owned()]).unwrap();
        assert_eq!(
            env_of(&prepared.env, "XDG_DATA_HOME"),
            data_dir.join("opencode").join("data")
        );
        assert_eq!(
            env_of(&prepared.env, "XDG_STATE_HOME"),
            data_dir.join("opencode").join("state")
        );
        assert_eq!(
            env_of(&prepared.env, "TMPDIR"),
            data_dir.join("opencode").join("tmp")
        );
        assert!(data_dir.join("opencode").join("tmp").is_dir());

        let data_root = root.path().join("elsewhere");
        let cfg = OpenCodeConfig {
            data_root: Some(data_root.clone()),
            ..Default::default()
        };
        let prepared = prepare(&cfg, &data_dir, &["login".to_owned()]).unwrap();
        assert_eq!(
            env_of(&prepared.env, "XDG_DATA_HOME"),
            data_root.join("data")
        );
        assert_eq!(
            prepared.stamp,
            Some(data_root.join(STAMP)),
            "the stamp must sit where the catalog watches it"
        );
    }

    fn env_of(env: &[(OsString, OsString)], key: &str) -> PathBuf {
        env.iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| PathBuf::from(value))
            .unwrap_or_else(|| panic!("{key} is not set"))
    }
}
