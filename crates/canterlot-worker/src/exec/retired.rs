//! Уборка исполнения в два этапа. Под защитой записи владения и регистрации актора
//! отделяем ровно проверенный каталог. Обход идёт уже вне обеих блокировок.
//! Имя корзины сохраняет поколение, имя внутри — inode, в том числе после перезапуска.

use super::{maintenance, procfs};
use crate::machine::nofollow;
use canterlot_proto::worker::ipc::{Ownership, OwnershipPhase};
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, StatxFlags, fchmod, fstat, mkdirat, openat,
    renameat_with, statat, statx, unlinkat,
};
use std::{
    fs::File,
    io::{self, Read},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use uuid::Uuid;

fn check(ok: bool) -> io::Result<()> {
    ok.then_some(())
        .ok_or_else(|| io::ErrorKind::PermissionDenied.into())
}

fn mount(fd: &OwnedFd) -> io::Result<u64> {
    let stat = statx(fd, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
    check(stat.stx_mask & StatxFlags::MNT_ID.bits() != 0)?;
    Ok(stat.stx_mnt_id)
}

fn owned(fd: &OwnedFd) -> io::Result<()> {
    check(fstat(fd)?.st_uid == rustix::process::geteuid().as_raw())
}

fn directory(parent: &OwnedFd, name: &std::ffi::CStr) -> io::Result<OwnedFd> {
    let fd = openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    check(mount(parent)? == mount(&fd)?)?;
    owned(&fd)?;
    Ok(fd)
}

fn child(parent: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    directory(parent, &std::ffi::CString::new(name)?)
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn inode(fd: &OwnedFd) -> io::Result<u64> {
    Ok(fstat(fd)?.st_ino)
}

pub(crate) fn bin_name(id: Uuid, generation: u64) -> String {
    format!(".retired-{id}-{generation}")
}

pub(super) fn root(data: &Path, identity: (u64, u64)) -> io::Result<OwnedFd> {
    let fd = nofollow::open_dir(data)?;
    let st = fstat(&fd)?;
    check((st.st_dev, st.st_ino) == identity && st.st_mode & 0o077 == 0)?;
    owned(&fd)?;
    child(&fd, "executions")
}

/// Вложенный каталог проверяется по уже открытому дескриптору. Ссылка удаляется
/// как запись, обычные файлы (в том числе с другими именами) прав не меняют.
fn empty(fd: &OwnedFd, depth: usize) -> io::Result<()> {
    check(depth < 256)?;
    let mut entries = Dir::read_from(fd)?;
    let mut writable = false;
    while let Some(entry) = entries.read() {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        if !writable {
            let mode = fstat(fd)?.st_mode;
            if mode & 0o300 != 0o300 {
                owned(fd)?;
                fchmod(fd, Mode::from_raw_mode(mode | 0o300))?;
            }
            writable = true;
        }
        let stat = statat(fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let flags = if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            let nested = directory(fd, name)?;
            check(inode(&nested)? == stat.st_ino)?;
            empty(&nested, depth + 1)?;
            check(statat(fd, name, AtFlags::SYMLINK_NOFOLLOW)?.st_ino == stat.st_ino)?;
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        unlinkat(fd, name, flags)?;
    }
    Ok(())
}

pub(super) struct Batch {
    root: OwnedFd,
    name: String,
    bin: OwnedFd,
}

impl Batch {
    pub(super) fn purge(self) -> io::Result<()> {
        check(inode(&child(&self.root, &self.name)?)? == inode(&self.bin)?)?;
        let mut entries = Dir::read_from(&self.bin)?;
        while let Some(entry) = entries.read() {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let dir = directory(&self.bin, name)?;
            check(name.to_bytes() == inode(&dir)?.to_string().as_bytes())?;
            empty(&dir, 0)?;
            check(inode(&directory(&self.bin, name)?)? == inode(&dir)?)?;
            unlinkat(&self.bin, name, AtFlags::REMOVEDIR)?;
        }
        check(inode(&child(&self.root, &self.name)?)? == inode(&self.bin)?)?;
        unlinkat(&self.root, self.name.as_str(), AtFlags::REMOVEDIR)?;
        Ok(())
    }
}

pub(super) fn resume(root: OwnedFd, name: String) -> io::Result<Option<Batch>> {
    let Some(bin) = optional(child(&root, &name))? else {
        return Ok(None);
    };
    check(fstat(&bin)?.st_mode & 0o077 == 0)?;
    Ok(Some(Batch { root, name, bin }))
}

fn stage(root: OwnedFd, dir: OwnedFd, id: Uuid, generation: u64) -> io::Result<Batch> {
    let name = bin_name(id, generation);
    let source = id.to_string();
    let target = inode(&dir)?.to_string();
    check(inode(&child(&root, &source)?)? == inode(&dir)?)?;
    match mkdirat(&root, name.as_str(), Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let bin = child(&root, &name)?;
    check(fstat(&bin)?.st_mode & 0o077 == 0)?;
    let mut entries = Dir::read_from(&bin)?;
    while let Some(entry) = entries.read() {
        check(matches!(entry?.file_name().to_bytes(), b"." | b".."))?;
    }
    renameat_with(
        &root,
        source.as_str(),
        &bin,
        target.as_str(),
        RenameFlags::NOREPLACE,
    )?;
    check(inode(&child(&bin, &target)?)? == inode(&dir)?)?;
    Ok(Batch { root, name, bin })
}

fn socket(parent: &OwnedFd, name: &str, remove: bool) -> io::Result<()> {
    let Some(stat) = optional(statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(Into::into))?
    else {
        return Ok(());
    };
    check(
        FileType::from_raw_mode(stat.st_mode) == FileType::Socket
            && stat.st_uid == rustix::process::geteuid().as_raw(),
    )?;
    let path = PathBuf::from(format!("/proc/self/fd/{}/{name}", parent.as_raw_fd()));
    check(!maintenance::is_live_socket(&path))?;
    if remove {
        check(statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?.st_ino == stat.st_ino)?;
        unlinkat(parent, name, AtFlags::empty())?;
    }
    Ok(())
}

pub(super) fn external_socket(runtime: Option<&Path>, id: Uuid, remove: bool) -> io::Result<()> {
    if let Some(runtime) = runtime
        && let Some(base) = optional(nofollow::open_dir(runtime).map_err(Into::into))?
        && let Some(sockets) = optional(child(&base, "canterlot"))?
    {
        socket(&sockets, &format!("{id}.sock"), remove)?;
    }
    Ok(())
}

pub(super) struct Candidate {
    root: OwnedFd,
    dir: Option<OwnedFd>,
    id: Uuid,
    generation: u64,
    runtime: Option<PathBuf>,
}

impl Candidate {
    pub(super) fn inspect(
        data: &Path,
        identity: (u64, u64),
        runtime: Option<PathBuf>,
        record: &Ownership,
    ) -> io::Result<Option<Self>> {
        let id = Uuid::parse_str(&record.execution_id).map_err(|_| io::ErrorKind::InvalidData)?;
        let executions = data.join("executions");
        let path = executions.join(id.to_string());
        let expected = maintenance::socket_path(runtime.as_deref(), &executions, id);
        check(
            !id.is_nil()
                && record.execution_id == id.to_string()
                && record.generation != 0
                && record.phase == OwnershipPhase::Released as i32
                && Path::new(&record.exec_dir) == path
                && Path::new(&record.ipc_socket) == expected,
        )?;
        let Some(root) = optional(root(data, identity))? else {
            return Ok(None);
        };
        let dir = optional(child(&root, &record.execution_id))?;
        if let Some(fd) = &dir {
            // Старый remove_dir_all мог уже удалить спецификацию. Если она осталась,
            // противоречие блокирует уборку; выбирать путь по ней нельзя.
            if let Some(file) = optional(nofollow::open_file(fd, "spec.toml").map_err(Into::into))?
            {
                let meta = file.metadata()?;
                check(meta.is_file() && meta.nlink() == 1 && meta.len() <= 4 * 1024 * 1024)?;
                let mut text = String::new();
                file.take(4 * 1024 * 1024 + 1).read_to_string(&mut text)?;
                let spec: crate::supervisor::PersistedSpec =
                    toml::from_str(&text).map_err(|_| io::ErrorKind::InvalidData)?;
                check(
                    spec.execution_id == id
                        && spec.generation == record.generation
                        && spec.ipc_socket.unwrap_or_else(|| path.join("ipc.sock")) == expected,
                )?;
            }
            socket(fd, "ipc.sock", false)?;
            check(procfs::find_supervisor(&path).is_none())?;
        }
        Ok(Some(Self {
            root,
            dir,
            id,
            generation: record.generation,
            runtime,
        }))
    }

    pub(super) fn claim(
        self,
        data: &Path,
        identity: (u64, u64),
        record: &Ownership,
    ) -> io::Result<Option<Batch>> {
        let current = root(data, identity)?;
        check(inode(&current)? == inode(&self.root)? && mount(&current)? == mount(&self.root)?)?;
        check(procfs::exited(
            record.supervisor_pid,
            record.supervisor_start_ticks,
        ))?;
        let now = optional(child(&current, &self.id.to_string()))?;
        check(now.as_ref().map(inode).transpose()? == self.dir.as_ref().map(inode).transpose()?)?;
        if let Some(dir) = &self.dir {
            socket(dir, "ipc.sock", false)?;
        }
        external_socket(self.runtime.as_deref(), self.id, true)?;
        if let Some(dir) = self.dir {
            stage(self.root, dir, self.id, self.generation).map(Some)
        } else {
            resume(self.root, bin_name(self.id, self.generation))
        }
    }
}

pub(super) fn stale(
    root: OwnedFd,
    id: Uuid,
    expected: u64,
    runtime: Option<&Path>,
    age: Duration,
    now: SystemTime,
) -> io::Result<Option<Batch>> {
    let dir = child(&root, &id.to_string())?;
    let meta = File::from(dir.try_clone()?).metadata()?;
    if meta.ino() != expected
        || !now
            .duration_since(meta.modified()?)
            .is_ok_and(|elapsed| elapsed > age)
    {
        return Ok(None);
    }
    socket(&dir, "ipc.sock", false)?;
    external_socket(runtime, id, false)?;
    stage(root, dir, id, 0).map(Some)
}
