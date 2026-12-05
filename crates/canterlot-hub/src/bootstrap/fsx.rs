//! Атомарная запись файлов и обход томов.

use std::{
    ffi::OsStr,
    fs::{self, File, Permissions},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, PermissionsExt, fchown, lchown},
    },
    path::Path,
};

use rustix::{
    fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, openat, statat},
    io::Errno,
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
    write_atomic_as(path, contents, mode, None)
}

/// Как [`write_atomic`], но с владельцем `owner` (uid, gid) ещё до rename: читатель с этим uid
/// не увидит файла, который не может открыть.
pub fn write_atomic_as(
    path: &Path,
    contents: &[u8],
    mode: u32,
    owner: Option<(u32, u32)>,
) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(contents)?;
    temporary
        .as_file()
        .set_permissions(Permissions::from_mode(mode))?;
    if let Some((uid, gid)) = owner {
        own_fd(temporary.as_file(), uid, gid)?;
    }
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    sync_dir(parent)
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Удаление, переживающее потерю питания.
pub fn remove_durable(path: &Path) -> io::Result<()> {
    fs::remove_file(path)?;
    sync_dir(path.parent().unwrap_or_else(|| Path::new(".")))
}

/// Обычный файл с одним именем; `None`, если по пути лежит что-то другое или ничего.
/// Ссылки не разыменовываются: часть томов пишут не только от root.
fn open_plain(path: &Path) -> io::Result<Option<File>> {
    match openat(CWD, path, FILE_FLAGS, Mode::empty()) {
        Ok(fd) => {
            let file = File::from(fd);
            let meta = file.metadata()?;
            Ok((meta.is_file() && meta.nlink() == 1).then_some(file))
        }
        Err(Errno::NOENT | Errno::LOOP | Errno::NXIO) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Содержимое обычного файла: `Ok(None)` — файла нет, ошибка — по пути не обычный файл.
pub fn read_plain(path: &Path) -> io::Result<Option<String>> {
    match open_plain(path)? {
        Some(mut file) => {
            let mut text = String::new();
            file.read_to_string(&mut text)?;
            Ok(Some(text))
        }
        None if exists(path)? => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a plain file",
        )),
        None => Ok(None),
    }
}

/// Обычный файл не длиннее `limit` байт; `None` — файла нет, по пути не обычный файл или
/// он длиннее. Для томов, где пишет и другой uid: чужое содержимое там не ошибка.
pub fn read_short(path: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let Some(file) = open_plain(path)? else {
        return Ok(None);
    };
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data)?;
    Ok((data.len() as u64 <= limit).then_some(data))
}

/// Как [`write_atomic`], но файл с тем же содержимым не переписывается. Читается не больше
/// ожидаемой длины и байта сверх неё: в томе другого uid может лежать что угодно.
pub fn write_if_changed(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    write_if_changed_as(path, contents, mode, None)
}

/// [`write_if_changed`], где заменяющий файл получает владельца `owner` ([`write_atomic_as`]).
pub fn write_if_changed_as(
    path: &Path,
    contents: &[u8],
    mode: u32,
    owner: Option<(u32, u32)>,
) -> io::Result<()> {
    if let Some(file) = open_plain(path)? {
        let mut current = Vec::new();
        (&file)
            .take(contents.len() as u64 + 1)
            .read_to_end(&mut current)?;
        if current == contents {
            if file.metadata()?.mode() & 0o7777 != mode {
                file.set_permissions(Permissions::from_mode(mode))?;
            }
            return Ok(());
        }
    }
    write_atomic_as(path, contents, mode, owner)
}

pub fn running_as_root() -> bool {
    rustix::process::geteuid().is_root()
}

/// Меняет владельца самой записи (не цели ссылки) в томе, который пишет только root. Без
/// root владельца сменить нельзя: так идут только тесты, команда `bootstrap` требует root.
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

const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn refused(what: &str, path: &Path) -> io::Error {
    io::Error::other(format!("refusing {what} at {}", path.display()))
}

fn own_fd(file: &File, uid: u32, gid: u32) -> io::Result<()> {
    let meta = file.metadata()?;
    if (meta.uid(), meta.gid()) != (uid, gid) {
        fchown(file, Some(uid), Some(gid))?;
    }
    Ok(())
}

/// Владелец одного файла каталога `dir`: открывается без перехода по ссылке и меняется
/// через дескриптор. Жёсткая ссылка отдала бы чужой файл, поэтому отвергается.
fn own_file_at(dir: &File, name: &OsStr, path: &Path, uid: u32, gid: u32) -> io::Result<()> {
    let file = match openat(dir, name, FILE_FLAGS, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::LOOP) => return Err(refused("a symlink", path)),
        Err(error) => return Err(error.into()),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(refused("a special file", path));
    }
    if meta.nlink() > 1 {
        return Err(refused("a hard link", path));
    }
    own_fd(&file, uid, gid)
}

fn open_root(root: &Path) -> io::Result<File> {
    Ok(File::from(openat(CWD, root, DIR_FLAGS, Mode::empty())?))
}

/// Владелец корня тома и перечисленных файлов, записанных самим `init`. Остальное
/// содержимое не обходится: том может писать другой uid, в том числе прямо сейчас.
pub fn own_listed(root: &Path, names: &[&str], uid: u32, gid: u32) -> io::Result<()> {
    let dir = open_root(root)?;
    for name in names {
        match statat(&dir, *name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => own_file_at(&dir, OsStr::new(name), &root.join(name), uid, gid)?,
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
    }
    own_fd(&dir, uid, gid)
}

/// Владелец всего дерева. Каждый уровень открывается относительно дескриптора родителя без
/// перехода по ссылкам и за пределы файловой системы корня; ссылки и особые файлы не
/// трогаются. Каталог меняется после содержимого, поэтому прерванный обход виден по корню.
/// `seam` зовётся между проверкой записи и её открытием (для тестов).
pub fn own_tree(
    root: &Path,
    uid: u32,
    gid: u32,
    skip: &[&Path],
    seam: &mut dyn FnMut(&Path),
) -> io::Result<()> {
    let dir = open_root(root)?;
    let device = dir.metadata()?.dev();
    Walk {
        uid,
        gid,
        device,
        skip,
        seam,
    }
    .directory(&dir, root)
}

struct Walk<'a> {
    uid: u32,
    gid: u32,
    device: u64,
    skip: &'a [&'a Path],
    seam: &'a mut dyn FnMut(&Path),
}

impl Walk<'_> {
    fn directory(&mut self, dir: &File, path: &Path) -> io::Result<()> {
        for entry in Dir::read_from(dir)? {
            let entry = entry?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if name == "." || name == ".." {
                continue;
            }
            let child = path.join(name);
            if self.skip.contains(&child.as_path()) {
                continue;
            }
            let stat = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            (self.seam)(&child);
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory => {
                    let sub = File::from(openat(dir, name, DIR_FLAGS, Mode::empty())?);
                    if sub.metadata()?.dev() != self.device {
                        return Err(refused("a mount point", &child));
                    }
                    self.directory(&sub, &child)?;
                }
                FileType::RegularFile => {
                    own_file_at(dir, name, &child, self.uid, self.gid)?;
                }
                _ => {}
            }
        }
        own_fd(dir, self.uid, self.gid)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// Владелец, на которого тест может сменить свои файлы: от root любой, иначе своя
    /// дополнительная группа.
    fn other_owner() -> Option<(u32, u32)> {
        if running_as_root() {
            return Some((12_345, 12_345));
        }
        let primary = rustix::process::getegid();
        let group = rustix::process::getgroups()
            .ok()?
            .into_iter()
            .find(|group| *group != primary);
        if group.is_none() {
            eprintln!("skipped: ownership tests need root or a supplementary group");
        }
        group.map(|group| (rustix::process::geteuid().as_raw(), group.as_raw()))
    }

    fn owner(path: &Path) -> (u32, u32) {
        let meta = fs::symlink_metadata(path).unwrap();
        (meta.uid(), meta.gid())
    }

    struct Tree {
        _dir: tempfile::TempDir,
        volume: std::path::PathBuf,
        outside: std::path::PathBuf,
    }

    fn tree() -> Tree {
        let dir = tempfile::tempdir().unwrap();
        let volume = dir.path().join("volume");
        let outside = dir.path().join("outside");
        fs::create_dir_all(volume.join("sub")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(volume.join("sub/file"), "x").unwrap();
        fs::write(outside.join("file"), "secret").unwrap();
        Tree {
            _dir: dir,
            volume,
            outside,
        }
    }

    #[test]
    fn walk_changes_the_volume_and_leaves_symlink_targets_alone() {
        let Some((uid, gid)) = other_owner() else {
            return;
        };
        let t = tree();
        let before = owner(&t.outside.join("file"));
        symlink(t.outside.join("file"), t.volume.join("to-file")).unwrap();
        symlink(&t.outside, t.volume.join("to-dir")).unwrap();
        own_tree(&t.volume, uid, gid, &[], &mut |_| {}).unwrap();
        assert_eq!(owner(&t.volume), (uid, gid));
        assert_eq!(owner(&t.volume.join("sub/file")), (uid, gid));
        assert_eq!(owner(&t.outside), before);
        assert_eq!(owner(&t.outside.join("file")), before);
    }

    #[test]
    fn walk_refuses_a_hard_link() {
        let Some((uid, gid)) = other_owner() else {
            return;
        };
        let t = tree();
        let before = owner(&t.outside.join("file"));
        fs::hard_link(t.outside.join("file"), t.volume.join("sub/linked")).unwrap();
        let error = own_tree(&t.volume, uid, gid, &[], &mut |_| {}).unwrap_err();
        assert!(error.to_string().contains("hard link"), "{error}");
        assert_eq!(owner(&t.outside.join("file")), before);
        // Корень меняется последним: прерванный обход повторится.
        assert_eq!(owner(&t.volume), before);
    }

    #[test]
    fn directory_swapped_for_a_symlink_mid_walk_does_not_escape() {
        let Some((uid, gid)) = other_owner() else {
            return;
        };
        let t = tree();
        let before = owner(&t.outside.join("file"));
        let sub = t.volume.join("sub");
        let mut swapped = false;
        // Шов вызывается после проверки записи и до её открытия.
        let result = own_tree(&t.volume, uid, gid, &[], &mut |path| {
            if path == sub && !swapped {
                swapped = true;
                fs::rename(&sub, t.volume.join("moved")).unwrap();
                symlink(&t.outside, &sub).unwrap();
            }
        });
        assert!(swapped);
        assert!(result.is_err(), "{result:?}");
        assert_eq!(owner(&t.outside), before);
        assert_eq!(owner(&t.outside.join("file")), before);
    }

    #[test]
    fn listed_files_only_and_no_links() {
        let Some((uid, gid)) = other_owner() else {
            return;
        };
        let t = tree();
        let before = owner(&t.outside.join("file"));
        fs::write(t.volume.join("token"), "t").unwrap();
        fs::write(t.volume.join("other"), "o").unwrap();
        own_listed(&t.volume, &["token", "absent"], uid, gid).unwrap();
        assert_eq!(owner(&t.volume), (uid, gid));
        assert_eq!(owner(&t.volume.join("token")), (uid, gid));
        assert_eq!(owner(&t.volume.join("other")), before);

        symlink(t.outside.join("file"), t.volume.join("ca.pem")).unwrap();
        assert!(own_listed(&t.volume, &["ca.pem"], uid, gid).is_err());
        fs::hard_link(t.outside.join("file"), t.volume.join("worker.toml")).unwrap();
        let error = own_listed(&t.volume, &["worker.toml"], uid, gid).unwrap_err();
        assert!(error.to_string().contains("hard link"), "{error}");
        assert_eq!(owner(&t.outside.join("file")), before);
    }

    #[test]
    fn replaced_file_gets_the_requested_owner() {
        let Some((uid, gid)) = other_owner() else {
            return;
        };
        let t = tree();
        let token = t.volume.join("token");
        write_if_changed_as(&token, b"new", 0o600, Some((uid, gid))).unwrap();
        assert_eq!(owner(&token), (uid, gid));
        assert_eq!(fs::read(&token).unwrap(), b"new");
    }

    #[test]
    fn unchanged_check_does_not_follow_a_symlink() {
        let t = tree();
        let target = t.outside.join("file");
        let link = t.volume.join("installation-id");
        symlink(&target, &link).unwrap();
        let mode = fs::metadata(&target).unwrap().mode();
        write_if_changed(&link, b"secret", 0o600).unwrap();
        assert_eq!(fs::metadata(&target).unwrap().mode(), mode);
        assert!(fs::symlink_metadata(&link).unwrap().is_file());
    }
}
