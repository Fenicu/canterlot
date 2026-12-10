//! Строка подключения роли `canterlot` в кластере compose: генерация, безопасное
//! чтение и подтверждение создания. Пароль живёт только в `hub/db.url`; в записи
//! установки остаются метаданные и хеш, по которым файл можно отличить от чужого.

use std::{
    fmt,
    io::{Read as _, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::Path,
};

use rustix::fs::{CWD, Mode, OFlags, RenameFlags, ResolveFlags, openat2, renameat_with};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{error::CtlError, fsx, layout::Layout, state::DbRoleReceipt};

/// Права строки подключения: владелец-установщик, группа хаба.
pub(crate) const MODE: u32 = 0o640;
/// Каноническая строка короче сотни байт; запас отделяет её от чужого файла.
const MAX_BYTES: u64 = 256;
const PASSWORD_HEX: usize = 64;

/// Снимок проверенной строки подключения. `Debug` не печатает пароль.
pub struct Snapshot {
    meta: std::fs::Metadata,
    password: String,
    sha256: String,
}

impl Snapshot {
    pub(crate) fn password(&self) -> &str {
        &self.password
    }

    pub(crate) fn gid(&self) -> u32 {
        self.meta.gid()
    }

    pub(crate) fn meta(&self) -> &std::fs::Metadata {
        &self.meta
    }

    pub(crate) fn sha256(&self) -> &str {
        &self.sha256
    }

    pub(crate) fn receipt(&self) -> DbRoleReceipt {
        DbRoleReceipt::of(&self.meta, self.sha256.clone())
    }
}

impl fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Snapshot")
            .field("meta", &self.meta)
            .field("password", &"<redacted>")
            .field("sha256", &self.sha256)
            .finish()
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        self.password.clear();
    }
}

/// Каноническая строка, которую установщик пишет в `hub/db.url`.
pub fn canonical_url(password: &str) -> String {
    format!("postgres://canterlot:{password}@postgres:5432/canterlot")
}

/// Новый пароль роли и его каноническая строка.
pub(crate) fn generate() -> Result<(String, String), CtlError> {
    let password = fsx::random_hex()?;
    let url = canonical_url(&password);
    Ok((password, url))
}

/// Хеш канонической строки для `Pending`.
pub(crate) fn digest(text: &str) -> String {
    hex(&Sha256::digest(text.as_bytes()))
}

/// Пароль из канонической строки установщика. Принимается только ровно та строка,
/// которую пишет [`canonical_url`], с 64 строчными hex-символами пароля: чужая,
/// старая или сокращённая строка доказательством не считается.
pub fn parse(text: &str) -> Result<String, CtlError> {
    let (prefix, rest) = text
        .split_once("postgres://canterlot:")
        .ok_or_else(|| unsafe_text("is not the compose database URL"))?;
    if !prefix.is_empty() {
        return Err(unsafe_text("is not the compose database URL"));
    }
    let (password, suffix) = rest
        .split_once("@postgres:5432/canterlot")
        .ok_or_else(|| unsafe_text("is not the compose database URL"))?;
    if !suffix.is_empty() || !strong(password) || canonical_url(password) != text {
        return Err(unsafe_text("is not the compose database URL"));
    }
    Ok(password.to_owned())
}

fn strong(password: &str) -> bool {
    password.len() == PASSWORD_HEX
        && password
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn unsafe_text(what: &str) -> CtlError {
    CtlError::Other(format!("db_role_credential_unsafe: {what}"))
}

/// Безопасный снимок `hub/db.url`: доверенные родители, `openat2` без символических и
/// магических ссылок, обычный файл с одной жёсткой ссылкой, владелец-установщик и
/// ровно `0640`. При подтверждении метаданные сверяются до чтения содержимого.
pub(crate) fn read(
    layout: &Layout,
    path: &Path,
    receipt: Option<&DbRoleReceipt>,
) -> Result<Option<Snapshot>, CtlError> {
    let Some(parent) = path.parent() else {
        return Err(unsafe_text("has no parent directory"));
    };
    if !trusted_parents(layout, parent)? {
        return Ok(None);
    }
    let before = match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(CtlError::Other(format!(
                "db_role_credential_unreadable: {}: {err}",
                path.display()
            )));
        }
        Ok(meta) => meta,
    };
    if before.file_type().is_symlink() || !before.is_file() {
        return Err(CtlError::Other(format!(
            "db_role_credential_unsafe: {} is not a plain file",
            path.display()
        )));
    }
    if let Some(receipt) = receipt
        && !receipt.matches_metadata(&before)
    {
        return Err(CtlError::Other(format!(
            "db_role_credential_changed: {} differs from the recorded creation",
            path.display()
        )));
    }
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = openat2(
        CWD,
        path,
        flags,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )
    .map_err(|err| {
        CtlError::Other(format!(
            "db_role_credential_unreadable: {}: {err}",
            path.display()
        ))
    })?;
    let mut file = std::fs::File::from(fd);
    let meta = file.metadata().map_err(|err| {
        CtlError::Other(format!(
            "db_role_credential_unreadable: {}: {err}",
            path.display()
        ))
    })?;
    let unsafe_file = || {
        CtlError::Other(format!(
            "db_role_credential_unsafe: {} is not a private installer-owned file",
            path.display()
        ))
    };
    if !meta.file_type().is_file()
        || meta.nlink() != 1
        || meta.uid() != rustix::process::geteuid().as_raw()
        || (meta.mode() & 0o777) != MODE
        || meta.len() > MAX_BYTES
    {
        return Err(unsafe_file());
    }
    if let Some(receipt) = receipt
        && !receipt.matches_metadata(&meta)
    {
        return Err(CtlError::Other(format!(
            "db_role_credential_changed: {} changed while it was being opened",
            path.display()
        )));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    let mut limited = (&mut file).take(MAX_BYTES + 1);
    limited.read_to_end(&mut bytes).map_err(|err| {
        CtlError::Other(format!(
            "db_role_credential_unreadable: {}: {err}",
            path.display()
        ))
    })?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(unsafe_file());
    }
    let text = String::from_utf8(bytes).map_err(|_| unsafe_text("is not UTF-8"))?;
    let password = parse(&text)?;
    let sha256 = digest(&text);
    if let Some(receipt) = receipt
        && !receipt.matches(&meta, &sha256)
    {
        return Err(CtlError::Other(format!(
            "db_role_credential_changed: {} differs from the recorded creation",
            path.display()
        )));
    }
    Ok(Some(Snapshot {
        meta,
        password,
        sha256,
    }))
}

/// Создаёт строку подключения атомарно и без замены: временный файл на том же каталоге
/// переименовывается с `RENAME_NOREPLACE`. Существующий путь не перезаписывается даже
/// при гонке; недописанный временный файл остаётся вне имени `db.url`.
pub(crate) fn create(layout: &Layout, path: &Path, text: &str) -> Result<(), CtlError> {
    let Some(parent) = path.parent() else {
        return Err(unsafe_text("has no parent directory"));
    };
    if !trusted_parents(layout, parent)? {
        return Err(CtlError::Other(format!(
            "db_role_credential_unsafe: parents of {} are missing",
            path.display()
        )));
    }
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(CtlError::Other(format!(
                "db_role_credential_unreadable: {}: {err}",
                path.display()
            )));
        }
        Ok(_) => {
            return Err(CtlError::Other(format!(
                "db_role_credential_foreign: {} already exists; adopt does not replace it",
                path.display()
            )));
        }
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("db.url");
    let temp = parent.join(format!(".{name}.{}.tmp", Uuid::now_v7()));
    let write = || -> Result<(), CtlError> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(MODE)
            .open(&temp)?;
        file.set_permissions(std::fs::Permissions::from_mode(MODE))?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok(())
    };
    if let Err(err) = write() {
        let _ = std::fs::remove_file(&temp);
        return Err(err);
    }
    match renameat_with(CWD, &temp, CWD, path, RenameFlags::NOREPLACE) {
        Ok(()) => {
            let _ = std::fs::File::open(parent)?.sync_all();
            Ok(())
        }
        Err(rustix::io::Errno::EXIST) => {
            let _ = std::fs::remove_file(&temp);
            Err(CtlError::Other(format!(
                "db_role_credential_foreign: {} appeared while adopt was writing it; adopt does not replace it",
                path.display()
            )))
        }
        Err(err) => {
            let _ = std::fs::remove_file(&temp);
            Err(CtlError::Other(format!(
                "db_role_credential_unwritable: {}: {err}",
                path.display()
            )))
        }
    }
}

/// Цепочка родителей от корня установки до каталога файла: обычные каталоги,
/// принадлежащие установщику и не открытые на запись группе или миру.
fn trusted_parents(layout: &Layout, path: &Path) -> Result<bool, CtlError> {
    if !path.starts_with(&layout.root) {
        return Err(CtlError::Other(format!(
            "db_role_credential_unsafe: {} is outside the installation root",
            path.display()
        )));
    }
    let rel = path.strip_prefix(&layout.root).unwrap_or(path);
    let mut current = layout.root.clone();
    for part in rel.components() {
        current.push(part);
        let meta = match std::fs::symlink_metadata(&current) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => {
                return Err(CtlError::Other(format!(
                    "db_role_credential_unreadable: {}: {err}",
                    current.display()
                )));
            }
            Ok(meta) => meta,
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(CtlError::Other(format!(
                "db_role_credential_unsafe: {} is not a plain directory",
                current.display()
            )));
        }
        if meta.uid() != rustix::process::geteuid().as_raw() {
            return Err(CtlError::Other(format!(
                "db_role_credential_unsafe: {} is not owned by the installer",
                current.display()
            )));
        }
        let mode = meta.mode() & 0o777;
        if mode & 0o022 != 0 {
            return Err(CtlError::Other(format!(
                "db_role_credential_unsafe: {} has mode {mode:o} and is writable by group or world",
                current.display()
            )));
        }
    }
    Ok(true)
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
    use std::{fs, path::PathBuf};

    use super::*;

    fn layout(root: &Path) -> Layout {
        Layout::new(root.to_path_buf(), None)
    }

    fn path(root: &Path) -> PathBuf {
        root.join("etc/canterlot/hub/db.url")
    }

    fn prepare_dir(root: &Path) {
        for dir in ["etc", "etc/canterlot", "etc/canterlot/hub"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::set_permissions(root.join(dir), fs::Permissions::from_mode(0o750)).unwrap();
        }
    }

    #[test]
    fn only_the_exact_canonical_strong_url_is_accepted() {
        let password = "ab".repeat(32);
        assert_eq!(parse(&canonical_url(&password)).unwrap(), password);
        for text in [
            "postgres://canterlot:s3cr%40t@postgres:5432/canterlot".into(),
            format!("postgres://canterlot:{password}@postgres:5432/canterlot\n"),
            format!(
                "postgres://canterlot:{}@postgres:5432/canterlot",
                "AB".repeat(32)
            ),
            format!("postgres://canterlot:{password}@postgres:5433/canterlot"),
            format!("postgres://canterlot:{password}@postgres:5432/other"),
        ] {
            assert!(parse(&text).is_err(), "{text}");
        }
    }

    #[test]
    fn create_is_atomic_and_never_replaces_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        prepare_dir(root);
        let path = path(root);
        let layout = layout(root);
        let (password, url) = generate().unwrap();
        create(&layout, &path, &url).unwrap();
        assert_eq!(
            read(&layout, &path, None).unwrap().unwrap().password(),
            password
        );

        let planted = canonical_url(&"cd".repeat(32));
        assert!(create(&layout, &path, &planted).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), url);
    }

    #[test]
    fn a_receipt_binds_the_metadata_and_content() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        prepare_dir(root);
        let path = path(root);
        let layout = layout(root);
        let (_, url) = generate().unwrap();
        create(&layout, &path, &url).unwrap();
        let snapshot = read(&layout, &path, None).unwrap().unwrap();
        let receipt = snapshot.receipt();
        assert!(read(&layout, &path, Some(&receipt)).unwrap().is_some());

        // Подмена содержимого: даже каноническая строка с тем же размером не проходит.
        let other = canonical_url(&"ef".repeat(32));
        fs::write(&path, &other).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(MODE)).unwrap();
        assert!(read(&layout, &path, Some(&receipt)).is_err());
    }

    #[test]
    fn hard_links_and_foreign_modes_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        prepare_dir(root);
        let path = path(root);
        let layout = layout(root);
        let (_, url) = generate().unwrap();
        create(&layout, &path, &url).unwrap();
        fs::hard_link(&path, root.join("etc/canterlot/hub/alias")).unwrap();
        assert!(read(&layout, &path, None).is_err());
        fs::remove_file(root.join("etc/canterlot/hub/alias")).unwrap();

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read(&layout, &path, None).is_err());
    }

    #[test]
    fn a_symlinked_parent_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        prepare_dir(root);
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        let hub = root.join("etc/canterlot/hub");
        fs::remove_dir(&hub).unwrap();
        std::os::unix::fs::symlink(&outside, &hub).unwrap();
        assert!(read(&layout(root), &path(root), None).is_err());
    }
}
