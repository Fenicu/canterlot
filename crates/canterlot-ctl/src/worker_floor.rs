//! Протокол барьера чтения локального хранилища воркера для установщика.
//! Общая короткая блокировка каталога и намерение отката связывают первый переход
//! воркера со сменой ссылки на релиз: ни одна сторона не полагается на устаревший снимок.

#[cfg(debug_assertions)]
use std::cell::RefCell;
use std::{
    fs,
    path::{Component, Path, PathBuf},
};

use rustix::fs::{FlockOperation, flock};

use crate::{fsx, layout::Layout};

pub(crate) const READER_FLOOR_MIN_VERSION: (u64, u64, u64) = (1, 76, 0);
pub(crate) const READER_FLOOR_VERSION: i64 = 2;
pub(crate) const FLOOR_WITNESS_FILE: &str = ".bound-reader-floor.toml";
pub(crate) const FLOOR_ROLLBACK_FILE: &str = ".bound-reader-rollback.toml";

#[derive(Debug)]
pub(crate) enum ReaderFloorState {
    Absent,
    Present,
    Ambiguous(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RollbackIntent {
    Absent,
    Known { operation: Option<String> },
    Foreign(String),
}

pub(crate) struct DataDirLock {
    file: fs::File,
}

impl Drop for DataDirLock {
    fn drop(&mut self) {
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

pub(crate) struct PreFloorSwitch {
    pub(crate) data_dir: PathBuf,
    pub(crate) created_dirs: Vec<PathBuf>,
    /// Намерение для этого каталога уже существовало до текущего открытия ворот.
    pub(crate) preexisting: bool,
}

#[cfg(debug_assertions)]
thread_local! {
    static BEFORE_DATA_DIR_LOCK: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
}

/// Тестовый шов: сигнал непосредственно перед фактическим захватом замка каталога.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn set_before_data_dir_lock_hook(hook: impl Fn() + 'static) {
    BEFORE_DATA_DIR_LOCK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(debug_assertions)]
fn run_before_data_dir_lock_hook() {
    BEFORE_DATA_DIR_LOCK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

#[cfg(not(debug_assertions))]
fn run_before_data_dir_lock_hook() {}

pub(crate) fn floor_aware(version: &str) -> bool {
    crate::worker::version_key(version).is_some_and(|key| key >= READER_FLOOR_MIN_VERSION)
}

pub(crate) fn floor_aware_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(floor_aware)
}

/// Фактический `data_dir` берём только из `worker.toml`; токен и остальные поля
/// не читаем, а содержимое конфигурации не попадает в ошибки.
pub(crate) fn configured_data_dir(layout: &Layout) -> Result<PathBuf, String> {
    let path = layout.worker_config_dir().join("worker.toml");
    let bytes = fsx::read_regular_bounded(&path, 256 * 1024).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "worker configuration is missing".to_owned()
        } else {
            "worker configuration cannot be read safely".to_owned()
        }
    })?;
    let text =
        String::from_utf8(bytes).map_err(|_| "worker configuration is not UTF-8".to_owned())?;
    let table: toml::Table =
        toml::from_str(&text).map_err(|_| "worker configuration cannot be parsed".to_owned())?;
    let raw = table
        .get("data_dir")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| "worker configuration has no data_dir".to_owned())?;
    let data_dir = PathBuf::from(raw);
    if !data_dir.is_absolute() {
        return Err("worker data_dir is not absolute".to_owned());
    }
    Ok(data_dir)
}

fn read_floor_metadata(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fsx::read_regular_bounded(path, 64 * 1024) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("worker metadata cannot be read safely".to_owned()),
    }
}

fn parse_floor_hub(bytes: &[u8]) -> Result<bool, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "hub metadata is not UTF-8".to_owned())?;
    let table: toml::Table =
        toml::from_str(text).map_err(|_| "hub metadata is invalid".to_owned())?;
    match table.get("restore_generation") {
        None => Ok(false),
        Some(toml::Value::String(generation)) => {
            generation
                .parse::<uuid::Uuid>()
                .map_err(|_| "plain restore generation is invalid".to_owned())?;
            Ok(false)
        }
        Some(toml::Value::Table(generation)) => {
            if generation.len() != 2 {
                return Err("versioned restore generation has unexpected fields".to_owned());
            }
            let version = generation
                .get("version")
                .and_then(toml::Value::as_integer)
                .ok_or_else(|| "versioned restore generation has no version".to_owned())?;
            if version != READER_FLOOR_VERSION {
                return Err(format!("unsupported restore generation version {version}"));
            }
            let uuid = generation
                .get("uuid")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| "versioned restore generation has no uuid".to_owned())?;
            uuid.parse::<uuid::Uuid>()
                .map_err(|_| "versioned restore generation UUID is invalid".to_owned())?;
            Ok(true)
        }
        Some(_) => Err("restore generation has an unsupported type".to_owned()),
    }
}

fn parse_floor_witness(bytes: &[u8]) -> Result<(), String> {
    let text =
        std::str::from_utf8(bytes).map_err(|_| "reader floor witness is not UTF-8".to_owned())?;
    let table: toml::Table =
        toml::from_str(text).map_err(|_| "reader floor witness is invalid".to_owned())?;
    if table.len() != 1
        || table.get("version").and_then(toml::Value::as_integer) != Some(READER_FLOOR_VERSION)
    {
        return Err("reader floor witness is invalid".to_owned());
    }
    Ok(())
}

pub(crate) fn inspect_reader_floor(data_dir: &Path) -> ReaderFloorState {
    let hub = match read_floor_metadata(&data_dir.join("hub.toml")) {
        Ok(Some(bytes)) => match parse_floor_hub(&bytes) {
            Ok(floor) => Some(floor),
            Err(detail) => return ReaderFloorState::Ambiguous(detail),
        },
        Ok(None) => None,
        Err(detail) => return ReaderFloorState::Ambiguous(detail),
    };
    let witness = match read_floor_metadata(&data_dir.join(FLOOR_WITNESS_FILE)) {
        Ok(Some(bytes)) => match parse_floor_witness(&bytes) {
            Ok(()) => Some(()),
            Err(detail) => return ReaderFloorState::Ambiguous(detail),
        },
        Ok(None) => None,
        Err(detail) => return ReaderFloorState::Ambiguous(detail),
    };
    match (hub, witness) {
        (Some(true), _) => ReaderFloorState::Present,
        (Some(false), None) | (None, None) => ReaderFloorState::Absent,
        (Some(false), Some(())) => ReaderFloorState::Ambiguous(
            "reader floor witness contradicts plain generation".to_owned(),
        ),
        (None, Some(())) => ReaderFloorState::Ambiguous(
            "reader floor witness exists without hub metadata".to_owned(),
        ),
    }
}

pub(crate) fn inspect_rollback_intent(data_dir: &Path) -> RollbackIntent {
    let bytes = match read_floor_metadata(&data_dir.join(FLOOR_ROLLBACK_FILE)) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return RollbackIntent::Absent,
        Err(detail) => return RollbackIntent::Foreign(detail),
    };
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(_) => return RollbackIntent::Foreign("rollback marker is not UTF-8".into()),
    };
    let table: toml::Table = match toml::from_str(text) {
        Ok(table) => table,
        Err(_) => return RollbackIntent::Foreign("rollback marker is invalid".into()),
    };
    if table.get("version").and_then(toml::Value::as_integer) != Some(1)
        || table.len() > 2
        || table
            .keys()
            .any(|key| key != "version" && key != "operation")
    {
        return RollbackIntent::Foreign("rollback marker has an unknown shape".into());
    }
    let operation = match table.get("operation") {
        None => None,
        Some(toml::Value::String(operation)) => {
            if operation.parse::<uuid::Uuid>().is_err() {
                return RollbackIntent::Foreign("rollback marker operation is invalid".into());
            }
            Some(operation.clone())
        }
        Some(_) => return RollbackIntent::Foreign("rollback marker operation is invalid".into()),
    };
    RollbackIntent::Known { operation }
}

fn ensure_private_data_dir(data_dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    match fs::symlink_metadata(data_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err("worker data directory is a symbolic link".to_owned());
        }
        Ok(meta) if meta.is_dir() => {
            if meta.permissions().mode() & 0o077 != 0 {
                return Err("worker data directory is not private".to_owned());
            }
            return Ok(());
        }
        Ok(_) => return Err("worker data directory is not a directory".to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("worker data directory cannot be inspected".to_owned()),
    }
    match fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(data_dir)
    {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err("worker data directory cannot be created".to_owned()),
    }
    let meta = fs::symlink_metadata(data_dir)
        .map_err(|_| "worker data directory cannot be inspected".to_owned())?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err("worker data directory is not a directory".to_owned());
    }
    if meta.permissions().mode() & 0o077 != 0 {
        return Err("worker data directory is not private".to_owned());
    }
    Ok(())
}

fn lock_dir_now(data_dir: &Path) -> Result<DataDirLock, String> {
    let file = fs::File::open(data_dir)
        .map_err(|_| "worker data directory cannot be opened for locking".to_owned())?;
    run_before_data_dir_lock_hook();
    flock(&file, FlockOperation::LockExclusive)
        .map_err(|_| "worker data directory lock failed".to_owned())?;
    Ok(DataDirLock { file })
}

pub(crate) fn lock_data_dir(data_dir: &Path) -> Result<DataDirLock, String> {
    ensure_private_data_dir(data_dir)?;
    lock_dir_now(data_dir)
}

/// Как `lock_data_dir`, но только под доверенным домашним каталогом пользователя:
/// root не создаёт и не блокирует произвольные пути из пользовательского конфига.
pub(crate) fn lock_root_private_data_dir(
    home: &Path,
    data_dir: &Path,
) -> Result<(DataDirLock, Vec<PathBuf>), String> {
    let rel = data_dir
        .strip_prefix(home)
        .map_err(|_| "worker data_dir is outside the worker home".to_owned())?;
    if rel.as_os_str().is_empty()
        || rel
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err("worker data_dir has unsafe path components under the worker home".to_owned());
    }
    let created = fsx::ensure_dir(home, data_dir, 0o700).map_err(|_| {
        "worker data directory cannot be created safely under the worker home".to_owned()
    })?;
    let meta = fs::symlink_metadata(data_dir)
        .map_err(|_| "worker data directory cannot be inspected".to_owned())?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err("worker data directory is not a directory".to_owned());
    }
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err("worker data directory is not private".to_owned());
        }
    }
    let lock = lock_dir_now(data_dir)?;
    Ok((lock, created))
}

fn write_intent_bytes(data_dir: &Path, operation: &str) -> Result<(), String> {
    if operation.parse::<uuid::Uuid>().is_err() {
        return Err("rollback marker operation is invalid".to_owned());
    }
    let bytes = format!("version = 1\noperation = \"{operation}\"\n");
    fsx::write_atomic_mode(&data_dir.join(FLOOR_ROLLBACK_FILE), bytes.as_bytes(), 0o600)
        .map_err(|_| "rollback marker cannot be written".to_owned())
}

pub(crate) fn write_rollback_intent(data_dir: &Path, operation: &str) -> Result<(), String> {
    match inspect_rollback_intent(data_dir) {
        RollbackIntent::Absent => write_intent_bytes(data_dir, operation),
        RollbackIntent::Known {
            operation: Some(existing),
        } if existing.as_str() == operation => Ok(()),
        RollbackIntent::Known { .. } => {
            Err("a rollback marker for another operation already exists".to_owned())
        }
        RollbackIntent::Foreign(detail) => Err(format!(
            "an unrecognized rollback marker exists and will not be overwritten: {detail}"
        )),
    }
}

fn remove_intent_file(data_dir: &Path) -> Result<(), String> {
    fs::remove_file(data_dir.join(FLOOR_ROLLBACK_FILE))
        .map_err(|_| "rollback marker cannot be removed".to_owned())?;
    fs::File::open(data_dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| "rollback marker directory cannot be synced".to_owned())
}

pub(crate) fn remove_owned_intent(data_dir: &Path, operation: &str) -> Result<(), String> {
    match inspect_rollback_intent(data_dir) {
        RollbackIntent::Absent => Ok(()),
        RollbackIntent::Known {
            operation: Some(existing),
        } if existing.as_str() == operation => remove_intent_file(data_dir),
        RollbackIntent::Known { .. } => {
            Err("rollback marker belongs to another operation and was kept".to_owned())
        }
        RollbackIntent::Foreign(detail) => {
            Err(format!("unrecognized rollback marker was kept: {detail}"))
        }
    }
}

fn settled_operation_exists(worker_ops_dir: &Path, operation: &str) -> Result<(), String> {
    let records = crate::ops::all(worker_ops_dir)
        .map_err(|_| "worker operation records cannot be read".to_owned())?;
    let Some(rec) = records
        .into_iter()
        .find(|rec| rec.id.0.as_str() == operation)
    else {
        return Err(format!(
            "rollback marker operation {operation} has no local operation record; marker preserved"
        ));
    };
    if !matches!(
        rec.kind,
        crate::ops::OpKind::Update | crate::ops::OpKind::Install
    ) {
        return Err(format!(
            "rollback marker operation {operation} is not a worker switch operation; marker preserved"
        ));
    }
    if rec.result.is_none() {
        return Err(format!(
            "rollback marker operation {operation} is not settled; marker preserved"
        ));
    }
    Ok(())
}

/// Снимает маркер только под уже взятым замком каталога данных и только когда
/// операция маркера подтверждена завершённой записью в каталоге операций воркера.
pub(crate) fn settle_marker_under_lock(
    data_dir: &Path,
    worker_ops_dir: &Path,
    expected: Option<&RollbackIntent>,
) -> Result<(), String> {
    let current = inspect_rollback_intent(data_dir);
    if let Some(expected) = expected
        && &current != expected
    {
        return Err(format!(
            "rollback marker changed during verification and was preserved: {current:?}"
        ));
    }
    match current {
        RollbackIntent::Absent => Ok(()),
        RollbackIntent::Known {
            operation: Some(operation),
        } => {
            settled_operation_exists(worker_ops_dir, &operation)?;
            remove_owned_intent(data_dir, &operation)
        }
        RollbackIntent::Known { operation: None } => {
            Err("ownerless rollback marker was preserved".to_owned())
        }
        RollbackIntent::Foreign(detail) => Err(format!(
            "unrecognized rollback marker was preserved: {detail}"
        )),
    }
}

pub(crate) fn lock_existing_private_data_dir(
    data_dir: &Path,
) -> Result<Option<DataDirLock>, String> {
    match fs::symlink_metadata(data_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err("worker data directory is a symbolic link".to_owned())
        }
        Ok(meta) if meta.is_dir() => {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err("worker data directory is not private".to_owned());
            }
            lock_dir_now(data_dir).map(Some)
        }
        Ok(_) => Err("worker data directory is not a directory".to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("worker data directory cannot be inspected".to_owned()),
    }
}

pub(crate) fn lock_root_existing_private_data_dir(
    home: &Path,
    data_dir: &Path,
) -> Result<Option<DataDirLock>, String> {
    let rel = data_dir
        .strip_prefix(home)
        .map_err(|_| "worker data_dir is outside the worker home".to_owned())?;
    if rel.as_os_str().is_empty()
        || rel
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err("worker data_dir has unsafe path components under the worker home".to_owned());
    }
    lock_existing_private_data_dir(data_dir)
}

pub(crate) fn data_dir_under_home_is_safe(home: &Path, data_dir: &Path) -> Result<(), String> {
    let rel = data_dir
        .strip_prefix(home)
        .map_err(|_| "worker data_dir is outside the worker home".to_owned())?;
    if rel.as_os_str().is_empty()
        || rel
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err("worker data_dir has unsafe path components under the worker home".to_owned());
    }
    Ok(())
}

/// Свежая проверка состояния под замком без записи намерения: используется до
/// подготовки стадии, пока сама смена ссылки ещё впереди.
pub(crate) fn check_absent_under_lock(data_dir: &Path) -> Result<(), String> {
    let _lock = lock_data_dir(data_dir)?;
    match inspect_reader_floor(data_dir) {
        ReaderFloorState::Absent => Ok(()),
        ReaderFloorState::Present => Err(
            "worker_reader_floor_requires_floor_aware_target: the worker data store already has a reader floor; install version 1.76.0 or newer".into(),
        ),
        ReaderFloorState::Ambiguous(detail) => Err(format!(
            "worker_reader_floor_ambiguous: {detail}; refusing a pre-floor target"
        )),
    }
}

pub(crate) fn open_pre_floor_switch(
    data_dir: &Path,
    operation: &str,
) -> Result<PreFloorSwitch, String> {
    let lock = lock_data_dir(data_dir)?;
    match inspect_reader_floor(data_dir) {
        ReaderFloorState::Absent => {}
        ReaderFloorState::Present => {
            return Err(
                "worker_reader_floor_requires_floor_aware_target: the worker data store already has a reader floor; install version 1.76.0 or newer".into(),
            );
        }
        ReaderFloorState::Ambiguous(detail) => {
            return Err(format!(
                "worker_reader_floor_ambiguous: {detail}; refusing a pre-floor target"
            ));
        }
    }
    write_rollback_intent(data_dir, operation)?;
    drop(lock);
    Ok(PreFloorSwitch {
        data_dir: data_dir.to_path_buf(),
        created_dirs: Vec::new(),
        preexisting: false,
    })
}

pub(crate) fn open_root_pre_floor_switch(
    home: &Path,
    data_dir: &Path,
    operation: &str,
) -> Result<PreFloorSwitch, String> {
    let (lock, created_dirs) = lock_root_private_data_dir(home, data_dir)?;
    match inspect_reader_floor(data_dir) {
        ReaderFloorState::Absent => {}
        ReaderFloorState::Present => {
            return Err(
                "worker_reader_floor_requires_floor_aware_target: the worker data store already has a reader floor; install version 1.76.0 or newer".into(),
            );
        }
        ReaderFloorState::Ambiguous(detail) => {
            return Err(format!(
                "worker_reader_floor_ambiguous: {detail}; refusing a pre-floor target"
            ));
        }
    }
    write_rollback_intent(data_dir, operation)?;
    drop(lock);
    Ok(PreFloorSwitch {
        data_dir: data_dir.to_path_buf(),
        created_dirs,
        preexisting: false,
    })
}
