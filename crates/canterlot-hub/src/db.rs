use std::str::FromStr as _;

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Каждая миграция, вшитая в бинарь: версия, описание и контрольная сумма в hex
/// (та же, что sqlx пишет в `_sqlx_migrations.checksum`). Выкат сверяет этот список
/// с применёнными миграциями живой базы, чтобы решить, нужен ли vzdump.
pub fn migration_manifest_json() -> String {
    let rows: Vec<serde_json::Value> = MIGRATOR
        .migrations
        .iter()
        .map(|migration| {
            let checksum: String = migration
                .checksum
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            serde_json::json!({
                "version": migration.version,
                "description": migration.description,
                "checksum": checksum,
            })
        })
        .collect();
    serde_json::json!({ "migrations": rows }).to_string()
}

/// Успешно применённые версии по возрастанию; пустой список — схемы ещё нет.
pub async fn applied_versions(pool: &sqlx::PgPool) -> Result<Vec<i64>, sqlx::Error> {
    let exists: bool = sqlx::query_scalar("select to_regclass('_sqlx_migrations') is not null")
        .fetch_one(pool)
        .await?;
    if !exists {
        return Ok(Vec::new());
    }
    sqlx::query_scalar("select version from _sqlx_migrations where success order by version")
        .fetch_all(pool)
        .await
}

/// База мигрирована выпуском новее бинаря.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("schema_newer_than_binary from={from} to={to}")]
pub struct SchemaNewer {
    /// Старшая версия схемы в базе.
    pub from: i64,
    /// Старшая версия, известная бинарю.
    pub to: i64,
}

/// Есть ли среди применённых миграций неизвестные `migrator`. Миграция sqlx отказала бы на
/// них сама, но не назвала бы обеих версий.
pub async fn schema_newer_than(
    pool: &sqlx::PgPool,
    migrator: &sqlx::migrate::Migrator,
) -> Result<Option<SchemaNewer>, sqlx::Error> {
    let applied = applied_versions(pool).await?;
    let unknown = applied
        .iter()
        .any(|version| !migrator.iter().any(|known| known.version == *version));
    Ok(unknown.then(|| SchemaNewer {
        from: applied.last().copied().unwrap_or(0),
        to: migrator
            .iter()
            .map(|migration| migration.version)
            .max()
            .unwrap_or(0),
    }))
}

/// Где стоит схема базы относительно миграций бинаря.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaState {
    /// Старшая применённая версия.
    pub from: i64,
    /// Старшая версия, известная бинарю.
    pub to: i64,
    /// Есть ли у бинаря неприменённые миграции.
    pub pending: bool,
}

pub async fn schema_state(
    pool: &sqlx::PgPool,
    migrator: &sqlx::migrate::Migrator,
) -> Result<SchemaState, sqlx::Error> {
    let applied = applied_versions(pool).await?;
    Ok(SchemaState {
        from: applied.iter().copied().max().unwrap_or(0),
        to: migrator
            .iter()
            .map(|migration| migration.version)
            .max()
            .unwrap_or(0),
        pending: migrator.iter().any(|migration| {
            migration.migration_type.is_up_migration() && !applied.contains(&migration.version)
        }),
    })
}

use std::time::Duration;

use futures_util::future::BoxFuture;
use sqlx::{PgConnection, PgPool, Postgres, SqlSafeStr as _, Transaction, migrate::MigrateError};
use uuid::Uuid;

/// Ошибки, которые PostgreSQL считает временными: взаимная блокировка и сбой
/// сериализации. Транзакция после них откатывается целиком и её можно повторить.
pub fn is_transient(error: &sqlx::Error) -> bool {
    matches!(
        error,
        sqlx::Error::Database(db)
            if matches!(db.code().as_deref(), Some("40P01") | Some("40001"))
    )
}

/// Небольшая пауза перед повтором: попытки разводятся, чтобы не столкнуться снова.
pub fn retry_delay(seed: Uuid, attempt: u32) -> Duration {
    let bytes = seed.as_bytes();
    let jitter = u16::from_be_bytes([bytes[14], bytes[15]]) as u64 % 40;
    Duration::from_millis(20 + jitter + u64::from(attempt) * 40)
}

/// Доменные ошибки знают, пришла ли она из временного сбоя базы.
pub trait TransientError {
    fn is_transient(&self) -> bool;
}

impl TransientError for sqlx::Error {
    fn is_transient(&self) -> bool {
        is_transient(self)
    }
}

macro_rules! transient_from_db {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl TransientError for $ty {
                fn is_transient(&self) -> bool {
                    match self {
                        Self::Db(error) => is_transient(error),
                        _ => false,
                    }
                }
            }
        )+
    };
}

transient_from_db!(
    crate::attachments::AttachmentError,
    crate::conversations::CreateError,
    crate::conversations::SettingsError,
    crate::conversations::UpdateError,
    crate::crunch::CrunchError,
    crate::groups::GroupError,
    crate::message_snippets::MessageSnippetError,
    crate::presets::PresetError,
    crate::scheduler::ScheduleError,
    crate::schedules::ScheduleError,
);

impl TransientError for crate::executions::ExecutionError {
    fn is_transient(&self) -> bool {
        match self {
            Self::Db(error) => is_transient(error),
            Self::ProviderBusy => true,
            _ => false,
        }
    }
}

impl TransientError for crate::session_tools::accept::AcceptError {
    fn is_transient(&self) -> bool {
        match self {
            Self::Db(error) => is_transient(error),
            Self::Busy => true,
            _ => false,
        }
    }
}

impl TransientError for crate::http::error::ApiError {
    fn is_transient(&self) -> bool {
        self.transient()
    }
}

/// Код выхода при сбое миграции: вид и версия, без текста ошибки базы.
pub fn migration_error_code(error: &MigrateError) -> String {
    let (kind, version) = match error {
        MigrateError::Execute(_) => ("execute", None),
        MigrateError::ExecuteMigration(_, version) => ("execute_migration", Some(version)),
        MigrateError::Source(_) => ("source", None),
        MigrateError::VersionMissing(version) => ("version_missing", Some(version)),
        MigrateError::VersionMismatch(version) => ("version_mismatch", Some(version)),
        MigrateError::VersionNotPresent(version) => ("version_not_present", Some(version)),
        MigrateError::VersionTooOld(version, _) => ("version_too_old", Some(version)),
        MigrateError::VersionTooNew(version, _) => ("version_too_new", Some(version)),
        MigrateError::Dirty(version) => ("dirty", Some(version)),
        _ => ("other", None),
    };
    match version {
        Some(version) => format!("migration_error kind={kind} version={version}"),
        None => format!("migration_error kind={kind}"),
    }
}

/// Начинает транзакцию так, чтобы отмена вызывающей задачи не оставила
/// соединение в открытой транзакции.
///
/// До sqlx 0.9.1 отмена между отправкой `BEGIN` и ответом могла оставить
/// транзакцию открытой на сервере. Теперь драйвер учитывает глубину до
/// ожидания ответа и при отмене ставит откат в очередь. В хабе сохраняем
/// единый путь начала транзакций, независимый от этой детали драйвера.
/// Отмена вызывающего лишь отсоединяет задачу, поэтому она завершит
/// `BEGIN`, а невостребованная транзакция откатится при `Drop`.
async fn start(
    pool: &PgPool,
    statement: Option<&'static str>,
) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    let pool = pool.clone();
    tokio::spawn(async move {
        let conn = pool.acquire().await?;
        let statement = statement.map(|statement| statement.into_sql_str());
        Transaction::begin(conn, statement).await
    })
    .await
    .map_err(|error| sqlx::Error::Protocol(format!("transaction task failed: {error}")))?
}

/// Открывает обычную транзакцию, переживая отмену вызывающей задачи.
pub async fn begin(pool: &PgPool) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    start(pool, None).await
}

/// Открывает транзакцию с собственным `BEGIN`, переживая отмену задачи.
///
/// Нужен для `BEGIN ISOLATION LEVEL ...`: изоляция задаётся до первого запроса
/// в одной команде, а не отдельным `SET TRANSACTION` после `BEGIN`.
pub async fn begin_with(
    pool: &PgPool,
    statement: &'static str,
) -> Result<Transaction<'static, Postgres>, sqlx::Error> {
    start(pool, Some(statement)).await
}

/// Выполняет `op` в одной транзакции: `Ok` фиксируется, `Err` синхронно
/// откатывается до возврата, не оставляя блокировок строк висеть в пуле.
pub async fn in_tx<T, E, F>(pool: &PgPool, op: F) -> Result<T, E>
where
    F: for<'c> FnOnce(&'c mut PgConnection) -> BoxFuture<'c, Result<T, E>>,
    E: From<sqlx::Error>,
{
    let mut tx = begin(pool).await?;
    match op(&mut tx).await {
        Ok(value) => {
            tx.commit().await?;
            Ok(value)
        }
        Err(error) => {
            let _ = tx.rollback().await;
            Err(error)
        }
    }
}

/// Отдельный пул из одного соединения под LISTEN: долгоживущее соединение не отнимает слот у запросов.
pub fn listener_pool(pool: &PgPool) -> PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with((*pool.connect_options()).clone())
}

/// Имя соединений хаба в `pg_stat_activity`: по нему `init` показывает, кто держит базу.
pub const HUB_APPLICATION_NAME: &str = "canterlot-hub";
/// Имя соединений `init`: проверка перед дампом отличает по нему свои соединения от хаба.
pub const BOOTSTRAP_APPLICATION_NAME: &str = "canterlot-bootstrap";
/// Имя соединений тестовой базы: их заводят `testkit` и `sqlx::test`, и проверка перед
/// дампом пропускает их так же, как свои. Проверка не полагается на имена чужих клиентов:
/// хаб прежних выпусков без имени всё равно останавливает обновление.
pub const TEST_APPLICATION_NAME: &str = "canterlot-test";

/// Пулы sqlx::test создаются отдельно и не используют этот after_connect.
pub async fn connect(url: &str) -> Result<sqlx::PgPool, sqlx::Error> {
    connect_with(url, &crate::config::DatabaseConfig::default()).await
}

/// Пул `init`: те же настройки, что у хаба, но своё имя в `pg_stat_activity`.
pub async fn connect_bootstrap(url: &str) -> Result<sqlx::PgPool, sqlx::Error> {
    connect_named(
        url,
        &crate::config::DatabaseConfig::default(),
        BOOTSTRAP_APPLICATION_NAME,
    )
    .await
}

/// Пул боевого хаба: размер и срок ожидания соединения берутся из `[database]`.
/// Медленное получение соединения sqlx пишет сам (`sqlx::pool::acquire`, порог 2 с).
pub async fn connect_with(
    url: &str,
    config: &crate::config::DatabaseConfig,
) -> Result<sqlx::PgPool, sqlx::Error> {
    connect_named(url, config, HUB_APPLICATION_NAME).await
}

async fn connect_named(
    url: &str,
    config: &crate::config::DatabaseConfig,
    application_name: &str,
) -> Result<sqlx::PgPool, sqlx::Error> {
    // Имя уходит в стартовом пакете: между соединением и проверкой нет окна без него.
    let options =
        sqlx::postgres::PgConnectOptions::from_str(url)?.application_name(application_name);
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(config.max_connections)
        .acquire_timeout(config.acquire_timeout)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("set lock_timeout = '5s'").execute(conn).await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{Connection as _, postgres::PgListener};

    #[test]
    fn manifest_lists_every_embedded_migration_with_its_checksum() {
        let manifest: serde_json::Value = serde_json::from_str(&migration_manifest_json()).unwrap();
        let rows = manifest["migrations"].as_array().unwrap();
        let on_disk = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations"))
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".sql")
            })
            .count();
        assert_eq!(rows.len(), on_disk, "the manifest must hold every file");
        assert_eq!(rows.len(), MIGRATOR.migrations.len());
        let versions: Vec<i64> = rows
            .iter()
            .map(|r| r["version"].as_i64().unwrap())
            .collect();
        assert!(versions.windows(2).all(|w| w[0] < w[1]), "versions ascend");
        for (row, migration) in rows.iter().zip(MIGRATOR.migrations.iter()) {
            let hex = row["checksum"].as_str().unwrap();
            assert_eq!(hex.len(), migration.checksum.len() * 2);
            assert!(
                hex.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            );
            assert_eq!(row["description"].as_str().unwrap(), migration.description);
        }
    }

    /// Пул из одного соединения: так брошенная транзакция достанется следующему
    /// началу, а не затеряется среди свободных соединений.
    fn single_connection(pool: &PgPool) -> PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy_with((*pool.connect_options()).clone())
    }

    #[sqlx::test(migrations = false)]
    async fn begin_with_prevents_an_abandoned_transaction(pool: PgPool) {
        let pool = single_connection(&pool);
        sqlx::query("select 1").execute(&pool).await.unwrap();
        // Даём задаче начать транзакцию и бросаем future вызывающего.
        {
            let mut begin = Box::pin(begin_with(
                &pool,
                "begin isolation level repeatable read read only",
            ));
            for _ in 0..3 {
                if futures_util::poll!(begin.as_mut()).is_ready() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
        // Следующее начало должно открыться чисто, без 25001.
        let mut tx = begin_with(&pool, "begin isolation level repeatable read read only")
            .await
            .expect("cancelled begin must not poison the pool");
        let one: i32 = sqlx::query_scalar("select 1")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(one, 1);
        tx.rollback().await.unwrap();
    }

    #[sqlx::test(migrations = false)]
    async fn in_tx_prevents_an_abandoned_transaction(pool: PgPool) {
        let pool = single_connection(&pool);
        sqlx::query("select 1").execute(&pool).await.unwrap();
        // Даём задаче начать транзакцию и бросаем future вызывающего.
        {
            let mut cancelled = Box::pin(in_tx(&pool, |conn| {
                Box::pin(async move {
                    sqlx::query("select 1").execute(&mut *conn).await?;
                    Ok::<_, sqlx::Error>(())
                })
            }));
            for _ in 0..3 {
                if futures_util::poll!(cancelled.as_mut()).is_ready() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        }
        let one: i32 = in_tx(&pool, |conn| {
            Box::pin(async move {
                sqlx::query("set transaction isolation level repeatable read read only")
                    .execute(&mut *conn)
                    .await?;
                sqlx::query_scalar("select 1").fetch_one(&mut *conn).await
            })
        })
        .await
        .unwrap();
        assert_eq!(one, 1);
    }

    #[sqlx::test(migrations = false)]
    async fn raw_cancelled_begin_rolls_back_on_the_same_connection(pool: PgPool) {
        let mut conn = pool.acquire().await.unwrap();
        let pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        sqlx::query("create temp table cancellation_probe (n int)")
            .execute(&mut *conn)
            .await
            .unwrap();
        let mut gate = begin(&pool).await.unwrap();
        sqlx::query("select pg_advisory_xact_lock(1)")
            .execute(&mut *gate)
            .await
            .unwrap();

        // Сервер уже выполнил BEGIN и запись, но до снятия блокировки
        // драйвер не получит завершающий ответ на всю команду.
        let blocked = async {
            while !sqlx::query_scalar::<_, bool>(
                "select pg_backend_pid() = any(pg_blocking_pids($1))",
            )
            .bind(pid)
            .fetch_one(&mut *gate)
            .await
            .unwrap()
            {}
        };
        tokio::select! {
            result = conn.begin_with(
                "begin; insert into cancellation_probe values (1); select pg_advisory_xact_lock(1)",
            ) => panic!("BEGIN finished before cancellation: {result:?}"),
            signal = tokio::time::timeout(Duration::from_secs(10), blocked) => {
                signal.expect("BEGIN did not reach the held lock");
            }
        }
        gate.rollback().await.unwrap();

        // Первым запросом на том же соединении отличаем откат и от фиксации,
        // и от оставшейся открытой транзакции.
        let state: (i32, i64) =
            sqlx::query_as("select pg_backend_pid(), count(*) from cancellation_probe")
                .fetch_one(&mut *conn)
                .await
                .unwrap();
        assert_eq!(state, (pid, 0));
        let mut tx = conn
            .begin_with("begin isolation level repeatable read")
            .await
            .unwrap();
        let isolation: String = sqlx::query_scalar("show transaction_isolation")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(isolation, "repeatable read");
        tx.rollback().await.unwrap();
    }

    /// Воспроизводим прежний сбой напрямую, оставив транзакцию открытой
    /// только на сервере. После первого запроса менять изоляцию уже поздно.
    #[sqlx::test(migrations = false)]
    async fn abandoned_server_transaction_rejects_isolation_with_25001(pool: PgPool) {
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query("begin").execute(&mut *conn).await.unwrap();
        sqlx::query("select 1").execute(&mut *conn).await.unwrap();
        let error = conn
            .begin_with("begin isolation level repeatable read")
            .await
            .expect_err("an abandoned transaction must reject a new isolation level");
        assert!(
            matches!(&error, sqlx::Error::Database(db) if db.code().as_deref() == Some("25001")),
            "unexpected error: {error}"
        );
        sqlx::query("rollback").execute(&mut *conn).await.unwrap();
    }

    /// Все начала транзакций хаба проходят через общую защиту от отмены.
    #[test]
    fn transaction_starts_bypassing_db_begin_are_rejected() {
        const ALLOW: &str = "db::begin: savepoint";
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let own_file = root.join("db.rs");
        let mut pending = vec![root];
        let mut offenders = Vec::new();
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                for entry in std::fs::read_dir(&path).unwrap() {
                    pending.push(entry.unwrap().path());
                }
                continue;
            }
            if path == own_file || path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            for (index, line) in source.lines().enumerate() {
                // Пометка разрешает вложенную точку сохранения на открытой транзакции.
                if line.contains(ALLOW) {
                    continue;
                }
                let code = line.split("//").next().unwrap_or("");
                let trimmed = code.trim_start();
                if trimmed.starts_with('*') || trimmed.starts_with("/*") {
                    continue;
                }
                if code.contains(".begin(") || code.contains("Transaction::begin(") {
                    offenders.push(format!("{}:{}: {}", path.display(), index + 1, line.trim()));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "начинайте транзакции хаба через db::begin/db::begin_with;\n\
             исключение — вложенная точка сохранения с пометкой «{ALLOW}»:\n{}",
            offenders.join("\n")
        );
    }

    /// Таблицы общей памяти трогает только `crate::memory`: область (домен и проект)
    /// входит в каждый запрос оттуда, и никакой другой SQL не должен её обходить.
    #[test]
    fn memory_tables_only_in_crate_memory() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let allowed = root.join("memory");
        let own_file = root.join("db.rs");
        let mut pending = vec![root];
        let mut offenders = Vec::new();
        while let Some(path) = pending.pop() {
            if path.is_dir() {
                if path == allowed {
                    continue;
                }
                for entry in std::fs::read_dir(&path).unwrap() {
                    pending.push(entry.unwrap().path());
                }
                continue;
            }
            if path == own_file || path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            for (index, line) in source.lines().enumerate() {
                if [
                    "memory_entries",
                    "memory_revisions",
                    "memory_events",
                    "memory_searches",
                    "memory_entry_usage",
                ]
                .iter()
                .any(|table| line.contains(table))
                {
                    offenders.push(format!("{}:{}: {}", path.display(), index + 1, line.trim()));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "таблицы памяти трогает только crate::memory (src/memory/):\n{}",
            offenders.join("\n")
        );
    }

    #[sqlx::test(migrations = false)]
    async fn listeners_do_not_take_query_slots(pool: PgPool) {
        let mut listeners = Vec::new();
        for _ in 0..8 {
            let mut listener = PgListener::connect_with(&listener_pool(&pool))
                .await
                .unwrap();
            listener.listen("canterlot_events").await.unwrap();
            listeners.push(listener);
        }
        let mut held = Vec::new();
        for _ in 0..5 {
            held.push(
                tokio::time::timeout(std::time::Duration::from_secs(5), pool.acquire())
                    .await
                    .expect("query slot must stay free")
                    .unwrap(),
            );
        }
    }
}
