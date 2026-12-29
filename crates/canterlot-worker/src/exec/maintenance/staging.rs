//! Отбор кэшей и короткие переносы разделены ожиданием хранилища. Открытый
//! target связывает переносы с проверкой замков, снимки записей — с отбором.

use crate::machine::{hotspots, nofollow};
use rustix::fs::{
    AtFlags, FileType, Mode, OFlags, RenameFlags, fstat, mkdirat, openat, renameat_with, statat,
};
use std::{
    fs, io,
    os::fd::{AsRawFd, OwnedFd},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use uuid::Uuid;

type Identity = (u64, u64);

fn identity(fd: &OwnedFd) -> io::Result<Identity> {
    let stat = fstat(fd)?;
    Ok((stat.st_dev, stat.st_ino))
}

fn checked(ok: bool) -> io::Result<()> {
    ok.then_some(())
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

fn directory(path: &Path) -> io::Result<OwnedFd> {
    Ok(nofollow::open_dir(path)?)
}

fn parent(path: &Path) -> io::Result<OwnedFd> {
    directory(path.parent().ok_or(io::ErrorKind::InvalidInput)?)
}

pub(in crate::exec) struct Roots {
    worktrees: OwnedFd,
    tree: OwnedFd,
    target: OwnedFd,
    trash: OnceLock<OwnedFd>,
}

impl Roots {
    pub(in crate::exec) fn open(tree: &Path) -> io::Result<Self> {
        let worktrees = parent(tree)?;
        let trash = OnceLock::new();
        match directory(&tree.with_file_name(super::TRASH_DIR)) {
            Ok(dir) => {
                let _ = trash.set(dir);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(Self {
            worktrees,
            tree: directory(tree)?,
            target: directory(&tree.join("target"))?,
            trash,
        })
    }

    fn verify(&self, tree: &Path) -> io::Result<()> {
        checked(
            identity(&self.tree)? == identity(&directory(tree)?)?
                && identity(&self.target)? == identity(&directory(&tree.join("target"))?)?
                && hotspots::cargo_signature(&self.target),
        )
    }

    fn trash(&self, path: &Path) -> io::Result<&OwnedFd> {
        checked(identity(&self.worktrees)? == identity(&parent(path)?)?)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        if self.trash.get().is_none() {
            mkdirat(&self.worktrees, name, Mode::from_raw_mode(0o700))?;
        }
        let current = directory(path)?;
        let expected = identity(&current)?;
        let pinned = self.trash.get_or_init(|| current);
        checked(identity(pinned)? == expected)?;
        Ok(pinned)
    }
}

// Не держим по дескриптору на каждый файл большой сборки. Перед переносом
// открываем не более одной порции и сверяем также время изменения inode.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Entry {
    parent: Identity,
    file: Identity,
    change: (i64, u64),
}

impl Entry {
    fn open(path: &Path) -> io::Result<(Self, OwnedFd, OwnedFd)> {
        let dir = parent(path)?;
        let file = openat(
            &dir,
            path.file_name().ok_or(io::ErrorKind::InvalidInput)?,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let stat = fstat(&file)?;
        checked(matches!(
            FileType::from_raw_mode(stat.st_mode),
            FileType::Directory | FileType::RegularFile
        ))?;
        let entry = Self {
            parent: identity(&dir)?,
            file: (stat.st_dev, stat.st_ino),
            change: (stat.st_ctime, stat.st_ctime_nsec),
        };
        Ok((entry, dir, file))
    }
}

#[derive(Clone)]
pub(in crate::exec) struct Planned {
    roots: Arc<Roots>,
    path: PathBuf,
    entry: Entry,
}

pub(in crate::exec) fn plan(roots: Roots, paths: Vec<PathBuf>) -> Vec<Planned> {
    let roots = Arc::new(roots);
    paths
        .into_iter()
        .filter_map(|path| {
            let (entry, _, _) = Entry::open(&path).ok()?;
            Some(Planned {
                path,
                entry,
                roots: roots.clone(),
            })
        })
        .collect()
}

pub(in crate::exec) struct Batch {
    roots: Arc<Roots>,
    name: String,
    id: Identity,
}

impl Batch {
    #[cfg(test)]
    pub(super) fn path(&self, trash: &Path) -> PathBuf {
        trash.join(&self.name)
    }

    pub(in crate::exec) fn purge(self) -> io::Result<()> {
        let trash = self.roots.trash.get().ok_or(io::ErrorKind::InvalidData)?;
        let stat = statat(trash, self.name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        checked((stat.st_dev, stat.st_ino) == self.id)?;
        fs::remove_dir_all(anchored(trash).join(self.name))
    }
}

pub(super) fn anchored(fd: &OwnedFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", fd.as_raw_fd()))
}

pub(in crate::exec) fn stage_paths(
    worktree: &Path,
    doomed: &[Planned],
    trash_root: &Path,
) -> io::Result<Option<Batch>> {
    let Some(first) = doomed.first() else {
        return Ok(None);
    };
    let roots = &first.roots;
    roots.verify(worktree)?;
    let mut pinned = Vec::with_capacity(doomed.len());
    for planned in doomed {
        let (current, dir, file) = Entry::open(&planned.path)?;
        checked(current == planned.entry && Arc::ptr_eq(roots, &planned.roots))?;
        pinned.push((dir, file));
    }
    let trash = roots.trash(trash_root)?;
    let name = Uuid::now_v7().to_string();
    mkdirat(trash, name.as_str(), Mode::from_raw_mode(0o700))?;
    let batch = openat(
        trash,
        name.as_str(),
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    for (index, (planned, (dir, file))) in doomed.iter().zip(pinned).enumerate() {
        let source = planned
            .path
            .file_name()
            .ok_or(io::ErrorKind::InvalidInput)?;
        let dest = index.to_string();
        let now = statat(&dir, source, AtFlags::SYMLINK_NOFOLLOW)?;
        checked((now.st_dev, now.st_ino) == identity(&file)?)?;
        renameat_with(&dir, source, &batch, dest.as_str(), RenameFlags::NOREPLACE)?;
        let moved = statat(&batch, dest.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        checked((moved.st_dev, moved.st_ino) == identity(&file)?)?;
    }
    Ok(Some(Batch {
        roots: roots.clone(),
        name,
        id: identity(&batch)?,
    }))
}
