//! Общий жизненный цикл копии ключа облачных раннеров: доверенные родители,
//! безопасное чтение снимка и проверка записанного подтверждения создания. Перенос и
//! очистка используют одни и те же проверки, чтобы не расходиться в правилах.

use std::{
    fmt,
    io::Read as _,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    path::{Path, PathBuf},
};

use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
use sha2::{Digest, Sha256};

use crate::{error::CtlError, layout::Layout, state::CloudKeyReceipt};

/// Предел размера ключа: настоящий JSON сервисного аккаунта — единицы килобайт.
pub(crate) const MAX_BYTES: u64 = 1024 * 1024;

/// Снимок файла ключа: путь, байты и их хеш одного безопасно прочитанного файла.
/// `Debug` не печатает содержимое.
#[derive(Clone, Eq, PartialEq)]
pub struct CloudKey {
    path: PathBuf,
    bytes: Vec<u8>,
    sha256: String,
}

impl CloudKey {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn digest(&self) -> &str {
        &self.sha256
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(crate) fn reload(&self, label: &str) -> Result<Self, CtlError> {
        read_snapshot(&self.path, label)
    }
}

impl fmt::Debug for CloudKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloudKey")
            .field("path", &self.path)
            .field("bytes", &"<redacted>")
            .field("sha256", &self.sha256)
            .finish()
    }
}

impl Drop for CloudKey {
    fn drop(&mut self) {
        self.bytes.fill(0);
    }
}

/// Родители каталога ключа: ниже корня установки это обычные каталоги установщика, не
/// символические ссылки и не открытые группе или миру на запись. Владелец — установщик:
/// чужой каталог, даже с подходящими правами, не считается доверенным.
pub(crate) fn verify_ancestors(layout: &Layout) -> Result<bool, CtlError> {
    let leaf = layout.cloud_key_dir();
    let parent = leaf.parent().ok_or_else(|| {
        CtlError::Other(format!(
            "cloud_key_dir_unsafe: {} has no parent",
            leaf.display()
        ))
    })?;
    verify_component_chain(layout, parent, "cloud_key_dir")
}

/// Цепочка каталогов ниже корня установки: обычные каталоги, владелец — установщик,
/// без записи группе и миру. Нужна и копии ключа, и копии ключа Gotify: доверенный
/// родитель не даёт подменить запись между проверкой и переименованием.
pub(crate) fn verify_component_chain(
    layout: &Layout,
    path: &Path,
    code: &str,
) -> Result<bool, CtlError> {
    let euid = rustix::process::geteuid().as_raw();
    let rel = path
        .strip_prefix(&layout.root)
        .map_err(|_| CtlError::Other(format!("path_outside_base: {}", path.display())))?;
    let mut current = layout.root.clone();
    for part in rel.components() {
        current.push(part);
        let meta = match std::fs::symlink_metadata(&current) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(CtlError::Other(format!(
                    "{code}_unsafe: {}: {err}",
                    current.display()
                )));
            }
            Ok(meta) => meta,
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(CtlError::Other(format!(
                "{code}_unsafe: {} is not a plain directory",
                current.display()
            )));
        }
        if meta.uid() != euid {
            return Err(CtlError::Other(format!(
                "{code}_unsafe: {} is owned by uid {}, not by the installer",
                current.display(),
                meta.uid()
            )));
        }
        let mode = meta.mode() & 0o777;
        if mode & 0o022 != 0 {
            return Err(CtlError::Other(format!(
                "{code}_unsafe: {} has mode {mode:o} and is writable by group or world",
                current.display()
            )));
        }
    }
    Ok(true)
}

/// `true` — каталог ключа уже есть и доверен; `false` — его нет.
pub(crate) fn verify_leaf_at(_layout: &Layout, dir: &Path, code: &str) -> Result<bool, CtlError> {
    let meta = match std::fs::symlink_metadata(dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(CtlError::Other(format!(
                "{code}_unsafe: {}: {err}",
                dir.display()
            )));
        }
        Ok(meta) => meta,
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(CtlError::Other(format!(
            "{code}_unsafe: {} is not a plain directory",
            dir.display()
        )));
    }
    let euid = rustix::process::geteuid().as_raw();
    if meta.uid() != euid {
        return Err(CtlError::Other(format!(
            "{code}_unsafe: {} is owned by uid {}, not by the installer",
            dir.display(),
            meta.uid()
        )));
    }
    let mode = meta.mode() & 0o777;
    if mode != 0o700 {
        return Err(CtlError::Other(format!(
            "{code}_unsafe: {} has mode {mode:o}, not 0700",
            dir.display()
        )));
    }
    Ok(true)
}

/// Проверяет родителей и существующий каталог ключа, ничего не создавая и не меняя.
pub(crate) fn verify_storage(layout: &Layout) -> Result<bool, CtlError> {
    verify_storage_at(layout, &layout.cloud_key_dir(), "cloud_key_dir")
}

pub(crate) fn verify_storage_at(layout: &Layout, dir: &Path, code: &str) -> Result<bool, CtlError> {
    let parent = dir.parent().ok_or_else(|| {
        CtlError::Other(format!("{code}_unsafe: {} has no parent", dir.display()))
    })?;
    if !verify_component_chain(layout, parent, code)? {
        return Ok(false);
    }
    verify_leaf_at(layout, dir, code)
}

/// Проверяет родителей, затем создаёт каталог ключа с `0700`, если его нет. Возвращает
/// `true`, если каталог создан этим вызовом; существующий каталог не перелечивается.
pub(crate) fn ensure_storage(layout: &Layout) -> Result<bool, CtlError> {
    ensure_storage_at(layout, &layout.cloud_key_dir(), "cloud_key_dir")
}

pub(crate) fn ensure_storage_at(layout: &Layout, dir: &Path, code: &str) -> Result<bool, CtlError> {
    let parent = dir.parent().ok_or_else(|| {
        CtlError::Other(format!("{code}_unsafe: {} has no parent", dir.display()))
    })?;
    if !verify_component_chain(layout, parent, code)? {
        return Err(CtlError::Other(format!(
            "{code}_unsafe: parents of {} are missing",
            dir.display()
        )));
    }
    let created = match std::fs::symlink_metadata(dir) {
        Ok(_) => false,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => true,
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(err) => {
                    return Err(CtlError::Other(format!(
                        "{code}_unsafe: {}: {err}",
                        dir.display()
                    )));
                }
            }
        }
        Err(err) => {
            return Err(CtlError::Other(format!(
                "{code}_unsafe: {}: {err}",
                dir.display()
            )));
        }
    };
    if !verify_leaf_at(layout, dir, code)? {
        return Err(CtlError::Other(format!(
            "{code}_unsafe: {} disappeared",
            dir.display()
        )));
    }
    Ok(created)
}

/// Один безопасный снимок файла: `openat2` без символических и магических ссылок,
/// `O_NONBLOCK`, затем проверка обычного файла с одной жёсткой ссылкой.
pub(crate) fn read_installed(
    path: &Path,
    label: &str,
    expected: Option<&CloudKeyReceipt>,
) -> Result<(std::fs::Metadata, CloudKey), CtlError> {
    read_installed_named(path, label, expected, "native_cloud_key")
}

/// То же с собственным именем ошибки: один и тот же безопасный снимок читают и ключ
/// облачных раннеров, и ключ уведомлений, но отказ должен называть свою настройку.
pub(crate) fn read_installed_named(
    path: &Path,
    label: &str,
    expected: Option<&CloudKeyReceipt>,
    code: &str,
) -> Result<(std::fs::Metadata, CloudKey), CtlError> {
    refuse_symlink_components(path, label, code)?;
    match std::fs::symlink_metadata(path) {
        Err(err) => {
            return Err(CtlError::Other(format!(
                "{code}_missing: {}: {err}",
                path.display()
            )));
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(CtlError::Other(format!(
                "{label} = {} is not a regular file; adopt copies only a regular file",
                path.display()
            )));
        }
        Ok(_) => {}
    }
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = openat2(
        CWD,
        path,
        flags,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )
    .map_err(|err| CtlError::Other(format!("{code}_unreadable: {}: {err}", path.display())))?;
    let mut file = std::fs::File::from(fd);
    let meta = file
        .metadata()
        .map_err(|err| CtlError::Other(format!("{code}_unreadable: {}: {err}", path.display())))?;
    if !meta.file_type().is_file() {
        return Err(CtlError::Other(format!(
            "{label} = {} is not a regular file; adopt copies only a regular file",
            path.display()
        )));
    }
    // Проверка с уже открытого дескриптора до первого байта содержимого.
    if let Some(expected) = expected
        && !expected.matches_metadata(&meta)
    {
        return Err(CtlError::Other(format!(
            "{label} = {} changed while it was being opened",
            path.display()
        )));
    }
    if meta.len() > MAX_BYTES {
        return Err(CtlError::Other(format!(
            "{label} = {} is larger than {MAX_BYTES} bytes; adopt does not copy it",
            path.display()
        )));
    }
    if meta.nlink() > 1 {
        return Err(CtlError::Other(format!(
            "{label} = {} has multiple hard links; adopt copies only a file with one name",
            path.display()
        )));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.by_ref()
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| CtlError::Other(format!("{code}_unreadable: {}: {err}", path.display())))?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(CtlError::Other(format!(
            "{label} = {} is larger than {MAX_BYTES} bytes; adopt does not copy it",
            path.display()
        )));
    }
    let sha256 = hex(&Sha256::digest(&bytes));
    Ok((
        meta,
        CloudKey {
            path: path.to_path_buf(),
            bytes,
            sha256,
        },
    ))
}

pub(crate) fn read_snapshot(path: &Path, label: &str) -> Result<CloudKey, CtlError> {
    read_installed(path, label, None).map(|(_, key)| key)
}

/// Снимок нативного файла с метаданными того же открытия: по ним проверяется доступ
/// учётной записи службы, а не по отдельному поиску имени.
pub(crate) fn read_native_snapshot(
    path: &Path,
    label: &str,
    code: &str,
) -> Result<(std::fs::Metadata, CloudKey), CtlError> {
    read_installed_named(path, label, None, code)
}

/// Безопасный снимок чужого (нативного) файла с собственным именем отказа.
#[cfg(test)]
pub(crate) fn read_snapshot_named(
    path: &Path,
    label: &str,
    code: &str,
) -> Result<CloudKey, CtlError> {
    read_installed_named(path, label, None, code).map(|(_, key)| key)
}

/// Проверяет подтверждение создания, не читая содержимое, пока не совпали метаданные
/// файла. Метаданные берутся и с пути, и с уже открытого дескриптора; `None` — файла нет.
pub(crate) fn read_verified(
    path: &Path,
    receipt: &CloudKeyReceipt,
    label: &str,
) -> Result<Option<(std::fs::Metadata, CloudKey)>, CtlError> {
    let before = match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(CtlError::Other(format!(
                "native_cloud_key_unreadable: {}: {err}",
                path.display()
            )));
        }
        Ok(meta) => meta,
    };
    refuse_symlink_components(path, label, "native_cloud_key")?;
    if before.file_type().is_symlink() || !before.is_file() {
        return Err(CtlError::Other(format!(
            "{label} = {} is not a plain file",
            path.display()
        )));
    }
    if !receipt.matches_metadata(&before) {
        return Err(CtlError::Other(format!(
            "{label} = {} differs from the recorded creation",
            path.display()
        )));
    }
    let (meta, key) = read_installed(path, label, Some(receipt))?;
    if !receipt.matches_metadata(&meta) || !receipt.matches(&meta, key.digest()) {
        return Err(CtlError::Other(format!(
            "{label} = {} changed while it was being opened",
            path.display()
        )));
    }
    Ok(Some((meta, key)))
}

/// Символическая ссылка в любом компоненте — отказ. Проверка нужна только для ясной
/// ошибки; открытие делает `openat2` с `RESOLVE_NO_SYMLINKS`.
fn refuse_symlink_components(path: &Path, label: &str, code: &str) -> Result<(), CtlError> {
    let mut current = PathBuf::new();
    for part in path.components() {
        current.push(part.as_os_str());
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(CtlError::Other(format!(
                    "{label} = {} has a symbolic link at {}; adopt does not follow it",
                    path.display(),
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(err) => {
                return Err(CtlError::Other(format!(
                    "{code}_unreadable: {}: {err}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opened_file_is_rejected_before_content_when_metadata_does_not_match() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.json");
        std::fs::write(&path, "{\"synthetic\":\"receipt-mismatch\"}").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let mut receipt = CloudKeyReceipt::of(&meta, "00".into());
        receipt.inode += 1;
        let err = read_installed(&path, "cloud key copy", Some(&receipt)).unwrap_err();
        assert!(
            err.to_string()
                .contains("changed while it was being opened"),
            "{err}"
        );
    }
}
