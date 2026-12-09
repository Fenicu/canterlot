//! Проверенный дамп перед миграцией инициализированной базы и учёт попытки обновления в
//! `backups/attempt.json` и его копии в `hub-etc`. Копия главная: том `backups` может
//! потеряться вместе с дампом, и без неё повтор принял бы промежуточную схему за исходную.
//!
//! Попытка открыта (`migrating`), пока хаб не стартовал на целевой или на нынешней схеме.
//! Повтор открытой попытки берёт её дамп и не снимает новый: база может стоять на
//! промежуточной схеме, а откатываться нужно к исходной. Об успешном старте говорит
//! отметка, которую `serve` пишет в `hub-data` ([`record_start`]): тома `backups` у хаба
//! нет. Следующий `bootstrap` закрывает по ней попытку и только тогда убирает лишние дампы.

use std::{
    fs, io,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Stdio,
};

use async_trait::async_trait;
use canterlot_dbtools::DumpTools;
use chrono::{DateTime, TimeDelta, Utc};
use percent_encoding::percent_decode_str;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, migrate::Migrator};
use tokio::process::Command;

use super::{AioPaths, BootstrapError, fsx};
use crate::db::{BOOTSTRAP_APPLICATION_NAME, TEST_APPLICATION_NAME};

/// Сколько дампов остаётся после успешного обновления.
const KEEP: usize = 5;

const STAMP: &str = "%Y%m%dT%H%M%SZ";

/// Команды клиента PostgreSQL: программа и первые аргументы. Тесты подставляют клиент из
/// контейнера базы; архив идёт через stdin и stdout, поэтому путь им не нужен.
#[derive(Debug, Clone)]
pub struct PgTools {
    pub pg_dump: Vec<String>,
    pub pg_restore: Vec<String>,
}

impl Default for PgTools {
    fn default() -> Self {
        Self {
            pg_dump: vec!["pg_dump".into()],
            pg_restore: vec!["pg_restore".into()],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum AttemptState {
    Migrating,
    Complete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Attempt {
    /// Версия схемы до первой миграции попытки.
    from: String,
    /// Версия схемы бинаря, который обновляет.
    to: String,
    /// Имя файла дампа в `backups`.
    dump: String,
    state: AttemptState,
}

#[derive(Debug, thiserror::Error)]
enum BackupError {
    #[error("io_error: {0}")]
    Io(#[from] io::Error),
    #[error("{tool}_failed status={status}")]
    Tool { tool: &'static str, status: String },
    #[error("dump_without_migrations")]
    NotHubDump,
}

impl From<BackupError> for BootstrapError {
    fn from(error: BackupError) -> Self {
        Self::failed("backup", error.to_string())
    }
}

fn io_error(error: io::Error) -> BootstrapError {
    BootstrapError::io("backup", &error)
}

struct HubDump<'a> {
    tools: &'a PgTools,
    database: &'a Url,
}

impl HubDump<'_> {
    /// Подключение задаётся окружением: пароль не должен попасть в список процессов.
    /// Stderr клиента идёт в журнал `init` как есть.
    async fn run(
        &self,
        tool: &'static str,
        command: &[String],
        args: &[&str],
        stdin: Stdio,
        stdout: Stdio,
    ) -> Result<Vec<u8>, BackupError> {
        let (program, first) = command.split_first().ok_or(BackupError::Tool {
            tool,
            status: "not_configured".into(),
        })?;
        let decode = |value: &str| percent_decode_str(value).decode_utf8_lossy().into_owned();
        let host = self.database.host_str().unwrap_or_default();
        let output = Command::new(program)
            .args(first)
            .args(args)
            .env("PGHOST", host.trim_matches(['[', ']']))
            .env("PGPORT", self.database.port().unwrap_or(5432).to_string())
            .env("PGUSER", decode(self.database.username()))
            .env(
                "PGPASSWORD",
                decode(self.database.password().unwrap_or_default()),
            )
            .env(
                "PGDATABASE",
                decode(self.database.path().trim_start_matches('/')),
            )
            .stdin(stdin)
            .stdout(stdout)
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?
            .wait_with_output()
            .await?;
        if !output.status.success() {
            return Err(BackupError::Tool {
                tool,
                status: output
                    .status
                    .code()
                    .map_or_else(|| "signal".into(), |code| code.to_string()),
            });
        }
        Ok(output.stdout)
    }
}

#[async_trait]
impl DumpTools for HubDump<'_> {
    type Error = BackupError;

    async fn dump(&self, archive: &Path) -> Result<(), BackupError> {
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(archive)?;
        self.run(
            "pg_dump",
            &self.tools.pg_dump,
            &["-Fc"],
            Stdio::null(),
            file.into(),
        )
        .await?;
        Ok(())
    }

    async fn list(&self, archive: &Path) -> Result<Vec<u8>, BackupError> {
        self.run(
            "pg_restore",
            &self.tools.pg_restore,
            &["--list"],
            fs::File::open(archive)?.into(),
            Stdio::piped(),
        )
        .await
    }

    async fn read(&self, archive: &Path) -> Result<(), BackupError> {
        self.run(
            "pg_restore",
            &self.tools.pg_restore,
            &["-f", "/dev/null"],
            fs::File::open(archive)?.into(),
            Stdio::null(),
        )
        .await?;
        Ok(())
    }

    fn without_migrations(&self) -> BackupError {
        BackupError::NotHubDump
    }
}

fn attempt_path(paths: &AioPaths) -> PathBuf {
    paths.backups.join("attempt.json")
}

/// Есть ли незакрытая попытка обновления: пока она есть, база может стоять на
/// промежуточной схеме, и возвращать прежние compose-файлы нельзя. Нечитаемая запись
/// считается открытой попыткой: неизвестно, что уже прошло.
pub fn open_attempt(paths: &AioPaths) -> bool {
    match read_attempt(paths) {
        Ok(Some(attempt)) => attempt.state == AttemptState::Migrating,
        Ok(None) => false,
        Err(_) => true,
    }
}

/// Копия в `hub-etc`; запись в `backups` — только когда копии нет.
fn read_attempt(paths: &AioPaths) -> Result<Option<Attempt>, BootstrapError> {
    match read_record(&paths.attempt_copy())? {
        Some(attempt) => Ok(Some(attempt)),
        None => read_record(&attempt_path(paths)),
    }
}

fn read_record(path: &Path) -> Result<Option<Attempt>, BootstrapError> {
    let Some(text) = fsx::read_plain(path).map_err(io_error)? else {
        return Ok(None);
    };
    let invalid = || BootstrapError::Restore {
        step: "backup",
        reason: "attempt_invalid".into(),
    };
    let attempt: Attempt = serde_json::from_str(&text).map_err(|_| invalid())?;
    // Имя без каталогов: по нему открывают и сохраняют файл в `backups`.
    let plain = Path::new(&attempt.dump).file_name() == Some(attempt.dump.as_ref());
    let versions = attempt.from.parse::<i64>().is_ok() && attempt.to.parse::<i64>().is_ok();
    (plain && versions)
        .then_some(Some(attempt))
        .ok_or_else(invalid)
}

/// Обе записи ложатся на диск до первой миграции.
fn write_attempt(paths: &AioPaths, attempt: &Attempt) -> Result<(), BootstrapError> {
    let text = serde_json::to_string(attempt)
        .map_err(|_| BootstrapError::failed("backup", "attempt_encode"))?;
    let text = format!("{text}\n");
    for path in [attempt_path(paths), paths.attempt_copy()] {
        fsx::write_atomic(&path, text.as_bytes(), 0o600).map_err(io_error)?;
    }
    Ok(())
}

/// Отметка успешного старта хаба на схеме `schema`.
pub fn record_start(marker: &Path, schema: i64) -> io::Result<()> {
    fsx::write_atomic(marker, format!("{schema}\n").as_bytes(), 0o644)
}

fn read_start(paths: &AioPaths) -> Result<Option<i64>, BootstrapError> {
    let text = fsx::read_plain(&paths.started_marker()).map_err(io_error)?;
    Ok(text.and_then(|text| text.trim().parse().ok()))
}

/// Отметка относится к тому, что было до попытки. Убирается после записи о ней: обрыв
/// между ними даст лишний дамп, а в обратном порядке ожила бы прежняя запись.
fn forget_start(paths: &AioPaths) -> Result<(), BootstrapError> {
    if fsx::exists(&paths.started_marker()).map_err(io_error)? {
        fsx::remove_durable(&paths.started_marker()).map_err(io_error)?;
    }
    Ok(())
}

/// Время из имени `pre-<from>-to-<to>-<время>.dump`, составленного [`dump_name`]; другие
/// файлы, в том числе названные человеком похоже, `bootstrap` не трогает.
fn stamp_of(name: &str) -> Option<&str> {
    let stem = name.strip_prefix("pre-")?.strip_suffix(".dump")?;
    let (from, rest) = stem.split_once("-to-")?;
    let (to, stamp) = rest.split_once('-')?;
    let version = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    // Разбор прощает короткие поля, поэтому время должно печататься обратно тем же.
    let at = chrono::NaiveDateTime::parse_from_str(stamp, STAMP).ok()?;
    (version(from) && version(to) && at.format(STAMP).to_string() == stamp).then_some(stamp)
}

fn names(dir: &Path) -> io::Result<Vec<String>> {
    fs::read_dir(dir)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect()
}

/// Оставляет [`KEEP`] новейших дампов; дамп последней попытки остаётся всегда.
fn prune(paths: &AioPaths, last: &str) -> io::Result<()> {
    let mut older: Vec<String> = names(&paths.backups)?
        .into_iter()
        .filter(|name| name != last && stamp_of(name).is_some())
        .collect();
    older.sort_by(|a, b| stamp_of(b).cmp(&stamp_of(a)));
    let keep = KEEP - usize::from(fsx::exists(&paths.backups.join(last))?);
    for name in older.into_iter().skip(keep) {
        fsx::remove_durable(&paths.backups.join(&name))?;
        tracing::info!(kind = "backup_pruned", dump = %name, "old dump removed");
    }
    Ok(())
}

/// Свободное имя: новый дамп не должен заменить прежний, даже снятый в ту же секунду.
fn dump_name(paths: &AioPaths, from: i64, to: i64, mut at: DateTime<Utc>) -> io::Result<String> {
    loop {
        let name = format!("pre-{from}-to-{to}-{}.dump", at.format(STAMP));
        if !fsx::exists(&paths.backups.join(&name))? {
            return Ok(name);
        }
        at += TimeDelta::seconds(1);
    }
}

/// Клиенты, которых проверка под дампом не считает чужими: сам `init`, healthcheck базы
/// (`pg_isready` представляется этим именем в `pg_stat_activity`) и пул тестовой базы.
/// Имя нового хаба (`canterlot-hub`) в список не входит: он и есть тот, кого нельзя
/// пускать под дамп. Хаб прежних выпусков не называет себя вовсе, и он тоже чужой.
const NOT_A_LIVE_CLIENT: [&str; 3] = [
    BOOTSTRAP_APPLICATION_NAME,
    TEST_APPLICATION_NAME,
    "pg_isready",
];

/// Только на пути, где есть что мигрировать: в базе не должно быть ни одного чужого
/// клиента. Новый `init` под живым хабом снял бы дамп без его последних записей, а прежний
/// бинарь увидел бы схему, которой не знает. Остановить стек — дело обновлялки
/// (`docker compose stop hub worker`); здесь только отказ, и он до первой записи пути.
async fn refuse_while_in_use(pool: &PgPool) -> Result<(), BootstrapError> {
    // Имя клиента — его собственный текст: в журнал идёт только печатное и короткое.
    let clients: Vec<(String, i32)> = sqlx::query_as(
        "select coalesce(nullif(application_name, ''), 'unnamed'), pid
           from pg_stat_activity
          where datname = current_database()
            and pid <> pg_backend_pid()
            and backend_type = 'client backend'
            and coalesce(application_name, '') <> all($1::text[])
          order by pid",
    )
    .bind(
        NOT_A_LIVE_CLIENT
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<String>>(),
    )
    .fetch_all(pool)
    .await
    .map_err(|error| BootstrapError::db("backup", &error))?;
    if clients.is_empty() {
        return Ok(());
    }
    let who = clients
        .iter()
        .map(|(name, pid)| {
            let name: String = name
                .chars()
                .map(|ch| if ch.is_ascii_graphic() { ch } else { '?' })
                .take(64)
                .collect();
            format!("{name} pid={pid}")
        })
        .collect::<Vec<_>>()
        .join(", ");
    Err(BootstrapError::HubStillRunning(who))
}

/// Вызывается под блокировкой `bootstrap` для базы с установкой, до миграций.
pub(super) async fn before_migration(
    pool: &PgPool,
    database: &Url,
    tools: &PgTools,
    paths: &AioPaths,
    migrator: &Migrator,
) -> Result<(), BootstrapError> {
    let crate::db::SchemaState { from, to, pending } = crate::db::schema_state(pool, migrator)
        .await
        .map_err(|error| BootstrapError::db("backup", &error))?;

    let mut open = None;
    if let Some(mut attempt) = read_attempt(paths)? {
        if attempt.state == AttemptState::Migrating {
            match read_start(paths)? {
                // Хаб стартовал на целевой схеме.
                Some(schema) if attempt.to.parse().is_ok_and(|to: i64| schema >= to) => {
                    attempt.state = AttemptState::Complete;
                    write_attempt(paths, &attempt)?;
                }
                // Хаб стартовал на нынешней схеме: он работал и писал в базу, попытка
                // кончилась.
                Some(schema) if schema >= from => {}
                // Отметки нет, или база с тех пор ушла дальше неё (прежний хаб
                // перезапустился посреди обновления): схема может быть промежуточной.
                _ => open = Some(attempt.clone()),
            }
        }
        if attempt.state == AttemptState::Complete
            && let Err(error) = prune(paths, &attempt.dump)
        {
            // Лишние дампы не повод не запускать хаб.
            tracing::warn!(kind = "backup_prune_failed", error = %error, "old dumps not removed");
        }
    }
    if !pending {
        return Ok(());
    }
    // Ограда нужна только тому запуску, который снимает дамп и мигрирует: `up -d` без
    // миграций (например, после правки `.env`) пересоздаёт `init` при живом хабе, и это
    // нормально. Проверка идёт до первой записи этого пути — до reuse, дампа и попытки.
    refuse_while_in_use(pool).await?;

    let tool = HubDump { tools, database };
    // База позади начала попытки: её откатили дальше, и тот дамп не про неё.
    if let Some(mut attempt) = open.filter(|open| open.from.parse().is_ok_and(|f: i64| f <= from)) {
        match canterlot_dbtools::verify(&tool, &paths.backups.join(&attempt.dump)).await {
            Ok(()) => {
                tracing::info!(
                    kind = "backup_reused",
                    dump = %attempt.dump,
                    "retrying the update with its original dump"
                );
                attempt.to = to.to_string();
                write_attempt(paths, &attempt)?;
                return forget_start(paths);
            }
            // Ни одна миграция не прошла: схема та же, и новый дамп ничего не теряет.
            Err(_) if attempt.from == from.to_string() => {}
            Err(error) => {
                return Err(BootstrapError::Restore {
                    step: "backup",
                    reason: format!("backup_unusable dump={} cause={error}", attempt.dump),
                });
            }
        }
    }

    // Остатки прерванных дампов: под блокировкой их никто не пишет.
    for name in names(&paths.backups).map_err(io_error)? {
        if name.starts_with("pre-") && name.ends_with(".dump.partial") {
            fsx::remove_durable(&paths.backups.join(name)).map_err(io_error)?;
        }
    }
    let name = dump_name(paths, from, to, Utc::now()).map_err(io_error)?;
    canterlot_dbtools::dump_verified(&tool, &paths.backups.join(&name)).await?;
    tracing::info!(kind = "backup_dumped", dump = %name, from, to, "database dumped and verified");
    write_attempt(
        paths,
        &Attempt {
            from: from.to_string(),
            to: to.to_string(),
            dump: name,
            state: AttemptState::Migrating,
        },
    )?;
    forget_start(paths)
}
