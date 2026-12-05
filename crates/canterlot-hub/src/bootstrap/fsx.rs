//! Атомарная запись файлов и обход томов.

use std::{
    fs::{self, File, Permissions},
    io::{self, Write},
    os::unix::fs::{MetadataExt, PermissionsExt, lchown},
    path::Path,
};

pub fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Есть ли в дереве хоть что-то кроме каталогов. Отсутствующий каталог пуст.
pub fn holds_files(dir: &Path) -> io::Result<bool> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || holds_files(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn ensure_mode(path: &Path, mode: u32) -> io::Result<()> {
    if fs::metadata(path)?.mode() & 0o7777 != mode {
        fs::set_permissions(path, Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Каталог с заданными правами; права существующего тоже выравниваются.
pub fn ensure_dir(path: &Path, mode: u32) -> io::Result<()> {
    fs::create_dir_all(path)?;
    ensure_mode(path, mode)
}

/// Временный файл, затем rename: читатель видит прежнее или новое содержимое целиком.
pub fn write_atomic(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(contents)?;
    temporary
        .as_file()
        .set_permissions(Permissions::from_mode(mode))?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    File::open(parent)?.sync_all()
}

/// Как [`write_atomic`], но файл с тем же содержимым не переписывается.
pub fn write_if_changed(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    match fs::read(path) {
        Ok(current) if current == contents => ensure_mode(path, mode),
        Ok(_) => write_atomic(path, contents, mode),
        Err(error) if error.kind() == io::ErrorKind::NotFound => write_atomic(path, contents, mode),
        Err(error) => Err(error),
    }
}

pub fn running_as_root() -> bool {
    rustix::process::geteuid().is_root()
}

/// Меняет владельца самой записи (не цели ссылки). Без root владельца сменить нельзя:
/// так идут только тесты, команда `bootstrap` требует root.
pub fn own(path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    if !running_as_root() {
        return Ok(());
    }
    let meta = fs::symlink_metadata(path)?;
    if (meta.uid(), meta.gid()) != (uid, gid) {
        lchown(path, Some(uid), Some(gid))?;
    }
    Ok(())
}

/// [`own`] для всего дерева; по символическим ссылкам не ходит. `skip` остаётся как есть.
pub fn own_tree(root: &Path, uid: u32, gid: u32, skip: &[&Path]) -> io::Result<()> {
    if skip.contains(&root) {
        return Ok(());
    }
    own(root, uid, gid)?;
    if fs::symlink_metadata(root)?.is_dir() {
        for entry in fs::read_dir(root)? {
            own_tree(&entry?.path(), uid, gid, skip)?;
        }
    }
    Ok(())
}
