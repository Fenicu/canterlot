//! Запись файлов установки. Утилита работает от root и пишет в том числе в домашний
//! каталог учётной записи воркера, поэтому ни один путь не проходит через символическую ссылку.

use std::{
    fmt::Write as _,
    fs,
    io::{self, Read as _, Write as _},
    os::unix::fs::{DirBuilderExt, MetadataExt as _, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use rustix::fs::{CWD, RenameFlags, renameat_with};
use rustix::io::Errno;
use uuid::Uuid;

use crate::error::CtlError;

/// Создаёт недостающие каталоги от `base` до `path` с `mode` и возвращает созданные
/// (сверху вниз). `base` доверенный (корень установки или домашний каталог); символическая
/// ссылка ниже него — отказ: root не должен идти по ссылке, подложенной владельцем каталога.
pub fn ensure_dir(base: &Path, path: &Path, mode: u32) -> Result<Vec<PathBuf>, CtlError> {
    let rel = path
        .strip_prefix(base)
        .map_err(|_| CtlError::Other(format!("path_outside_base: {}", path.display())))?;
    let mut created = Vec::new();
    let mut current = base.to_path_buf();
    for part in rel.components() {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(CtlError::Other(format!(
                    "symlink_refused: {}",
                    current.display()
                )));
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(CtlError::Other(format!(
                    "not_a_directory: {}",
                    current.display()
                )));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::DirBuilder::new().mode(mode).create(&current)?;
                fs::set_permissions(&current, fs::Permissions::from_mode(mode))?;
                created.push(current.clone());
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(created)
}

/// Читает небольшой обычный файл, не следуя символическим ссылкам и не блокируясь на
/// FIFO. Сгенерированный файл пишет установщик, но чужой файл на его месте не должен
/// попасть в сверку. Отсутствие файла — `NotFound`, остальное — ошибка чтения.
pub fn read_regular_bounded(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() || meta.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file with one link",
        ));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "file too large"));
    }
    Ok(bytes)
}

/// Атомарная запись с правами с момента создания: секрет ни на миг не читается другими.
pub fn write_atomic_mode(path: &Path, bytes: &[u8], mode: u32) -> Result<(), CtlError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let tmp = parent.join(format!(".{name}.{}.tmp", Uuid::now_v7()));
    let mut file = fs::File::options()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    if take_fail_before_rename(path) {
        let _ = fs::remove_file(&tmp);
        return Err(CtlError::Other(
            "injected atomic write failure before rename".into(),
        ));
    }
    // rename заменяет саму ссылку, если она там была, и не идёт по ней.
    fs::rename(&tmp, path)?;
    if take_fail_atomic_sync(path) {
        return Err(CtlError::Other(
            "injected atomic parent sync failure".into(),
        ));
    }
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// Атомарно создаёт файл, не заменяя существующий даже гонкой: временный файл
/// переименовывается с `RENAME_NOREPLACE`. `false` означает, что путь уже занят.
pub fn write_new_atomic_mode(path: &Path, bytes: &[u8], mode: u32) -> Result<bool, CtlError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let tmp = parent.join(format!(".{name}.{}.tmp", Uuid::now_v7()));
    let mut file = fs::File::options()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    match renameat_with(CWD, &tmp, CWD, path, RenameFlags::NOREPLACE) {
        Ok(()) => {
            fs::File::open(parent)?.sync_all()?;
            Ok(true)
        }
        Err(err) if err == Errno::EXIST => {
            let _ = fs::remove_file(&tmp);
            Ok(false)
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            Err(std::io::Error::from(err).into())
        }
    }
}

/// Записывает файл, только если его ещё нет; существующий не трогает и возвращает false.
pub fn write_new(path: &Path, bytes: &[u8], mode: u32) -> Result<bool, CtlError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(CtlError::Other(format!(
            "symlink_refused: {}",
            path.display()
        ))),
        Ok(_) => Ok(false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            write_atomic_mode(path, bytes, mode)?;
            Ok(true)
        }
        Err(err) => Err(err.into()),
    }
}

/// 32 случайных байта в hex: пароль базы, секрет прокси.
pub fn random_hex() -> Result<String, CtlError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| CtlError::Other(format!("random_failed: {err}")))?;
    let mut out = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

/// Относительная ссылка `link -> target`, заменяемая атомарно.
pub fn replace_symlink(target: &Path, link: &Path) -> Result<(), CtlError> {
    let parent = link.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".link.{}.tmp", Uuid::now_v7()));
    std::os::unix::fs::symlink(target, &tmp)?;
    fs::rename(&tmp, link)?;
    Ok(())
}

#[derive(Debug)]
pub enum LinkSwitchError {
    BeforeRename(CtlError),
    AfterRenameSync(CtlError),
}

#[cfg(debug_assertions)]
thread_local! {
    static FAIL_NEXT_LINK_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(debug_assertions)]
thread_local! {
    static FAIL_NEXT_ATOMIC_SYNC: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Тестовый шов: следующая атомарная запись файла с указанным суффиксом имени падает
/// после переименования, но до синхронизации родительского каталога.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn fail_next_atomic_parent_sync_for(suffix: &str) {
    FAIL_NEXT_ATOMIC_SYNC.with(|flag| *flag.borrow_mut() = Some(suffix.to_owned()));
}

#[cfg(debug_assertions)]
fn take_fail_atomic_sync(path: &Path) -> bool {
    FAIL_NEXT_ATOMIC_SYNC.with(|flag| {
        let mut armed = flag.borrow_mut();
        let matches = armed
            .as_deref()
            .is_some_and(|suffix| path.to_string_lossy().ends_with(suffix));
        if matches {
            armed.take();
        }
        matches
    })
}

#[cfg(not(debug_assertions))]
fn take_fail_atomic_sync(_path: &Path) -> bool {
    false
}

#[cfg(debug_assertions)]
thread_local! {
    static FAIL_ATOMIC_BEFORE_RENAME: std::cell::RefCell<Option<(String, PathBuf)>> =
        const { std::cell::RefCell::new(None) };
}

/// Тестовый шов: следующая атомарная запись файла с указанным суффиксом падает до
/// переименования, как только существует файл-маркер (например, после запуска helper).
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn fail_next_atomic_before_rename_when_file_exists(suffix: &str, marker: impl Into<PathBuf>) {
    FAIL_ATOMIC_BEFORE_RENAME.with(|flag| {
        *flag.borrow_mut() = Some((suffix.to_owned(), marker.into()));
    });
}

#[cfg(debug_assertions)]
fn take_fail_before_rename(path: &Path) -> bool {
    FAIL_ATOMIC_BEFORE_RENAME.with(|flag| {
        let mut armed = flag.borrow_mut();
        let matches = armed.as_ref().is_some_and(|(suffix, marker)| {
            path.to_string_lossy().ends_with(suffix.as_str()) && marker.exists()
        });
        if matches {
            armed.take();
        }
        matches
    })
}

#[cfg(not(debug_assertions))]
fn take_fail_before_rename(_path: &Path) -> bool {
    false
}

/// Тестовый шов: следующая синхронизация каталога после переименования ссылки падает.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn fail_next_symlink_parent_sync() {
    FAIL_NEXT_LINK_SYNC.with(|flag| flag.set(true));
}

#[cfg(debug_assertions)]
fn take_fail_link_sync() -> bool {
    FAIL_NEXT_LINK_SYNC.with(|flag| flag.replace(false))
}

#[cfg(not(debug_assertions))]
fn take_fail_link_sync() -> bool {
    false
}

fn sync_dir_after_link(parent: &Path) -> Result<(), CtlError> {
    if take_fail_link_sync() {
        return Err(CtlError::Other(
            "injected symlink parent sync failure".into(),
        ));
    }
    fs::File::open(parent)
        .and_then(|dir| dir.sync_all())
        .map_err(CtlError::from)
}

/// Синхронизирует родительский каталог ссылки без её изменения: нужно, чтобы
/// подтвердить долговечность уже выбранной ссылки перед снятием намерения.
pub fn sync_link_parent(link: &Path) -> Result<(), CtlError> {
    let parent = link.parent().unwrap_or_else(|| Path::new("."));
    sync_dir_after_link(parent)
}

/// Атомарная замена ссылки с синхронизацией родительского каталога до возврата:
/// без неё после сбоя питания старая ссылка может пережить новые данные. Ошибка
/// различает отказ до переименования и отказ синхронизации уже подменённой ссылки.
pub fn replace_symlink_synced(target: &Path, link: &Path) -> Result<(), LinkSwitchError> {
    let parent = link.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".link.{}.tmp", Uuid::now_v7()));
    std::os::unix::fs::symlink(target, &tmp)
        .map_err(|err| LinkSwitchError::BeforeRename(CtlError::from(err)))?;
    if let Err(err) = fs::rename(&tmp, link) {
        let _ = fs::remove_file(&tmp);
        return Err(LinkSwitchError::BeforeRename(CtlError::from(err)));
    }
    if let Err(err) = sync_dir_after_link(parent) {
        return Err(LinkSwitchError::AfterRenameSync(err));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_dir_refuses_planted_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let home = dir.path().join("home");
        fs::create_dir(&home).unwrap();
        std::os::unix::fs::symlink(&outside, home.join(".config")).unwrap();
        assert!(ensure_dir(&home, &home.join(".config/canterlot"), 0o700).is_err());
        assert!(!outside.join("canterlot").exists());
    }

    #[test]
    fn read_regular_bounded_refuses_links_and_oversize() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("compose.yaml");
        fs::write(&path, b"one\n").unwrap();
        assert_eq!(read_regular_bounded(&path, 16).unwrap(), b"one\n");
        assert!(read_regular_bounded(&path, 2).is_err());
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(read_regular_bounded(&link, 16).is_err());
        let missing = dir.path().join("missing");
        assert_eq!(
            read_regular_bounded(&missing, 16).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn write_new_keeps_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        assert!(write_new(&path, b"one", 0o600).unwrap());
        assert!(!write_new(&path, b"two", 0o600).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"one");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn write_new_atomic_mode_never_replaces_an_existing_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("csp.txt");
        assert!(write_new_atomic_mode(&path, b"one", 0o644).unwrap());
        assert!(!write_new_atomic_mode(&path, b"two", 0o600).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"one");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }
}
