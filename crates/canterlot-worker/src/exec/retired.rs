//! Уборка исполнения в два этапа. Под защитой записи владения и регистрации актора
//! отделяем ровно проверенный каталог. Обход идёт уже вне обеих блокировок.
//! Имя корзины сохраняет поколение, имя внутри — inode, в том числе после перезапуска.

use super::{maintenance, procfs};
use crate::machine::nofollow;
use canterlot_proto::worker::ipc::{Ownership, OwnershipPhase};
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, RenameFlags, StatxFlags, fchmod, fstat, linkat, mkdirat,
    openat, renameat_with, statat, statx, unlinkat,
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

fn data_root(data: &Path, identity: (u64, u64)) -> io::Result<OwnedFd> {
    let fd = nofollow::open_dir(data)?;
    let st = fstat(&fd)?;
    check((st.st_dev, st.st_ino) == identity && st.st_mode & 0o077 == 0)?;
    owned(&fd)?;
    Ok(fd)
}

pub(super) fn root(data: &Path, identity: (u64, u64)) -> io::Result<OwnedFd> {
    child(&data_root(data, identity)?, "executions")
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

// После удаления корзины и уплотнения владения исходное имя всё ещё нельзя
// считать ничейным. Пустая отметка не зависит от формата журнала. Подготовка
// до записи владения может предшествовать первому настоящему запуску того же id.
const RECEIPTS: &str = ".retired";

fn receipt(id: Uuid, generation: u64) -> String {
    if generation == 0 {
        format!("{id}.preparation")
    } else {
        id.to_string()
    }
}

fn marked(data: &OwnedFd, name: &str) -> io::Result<bool> {
    let Some(dir) = optional(child(data, RECEIPTS))? else {
        return Ok(false);
    };
    match statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn persist(data: &OwnedFd, marker: &str) -> io::Result<OwnedFd> {
    match mkdirat(data, RECEIPTS, Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let dir = child(data, RECEIPTS)?;
    check(fstat(&dir)?.st_mode & 0o077 == 0)?;
    match nofollow::create_file(&dir, marker) {
        Ok(_) | Err(rustix::io::Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    nofollow::sync_dir(&dir)?;
    nofollow::sync_dir(data)?;
    Ok(dir)
}

const ATTEMPT: &str = ".attempt";

fn witness(id: Uuid, dir: &OwnedFd) -> io::Result<String> {
    Ok(format!("{id}.attempt-{}", inode(dir)?))
}

/// До публикации имени закрепляем за этим inode собственный пустой файл.
/// Копия спецификации и даже копия самого файла не заменяют жёсткую ссылку.
/// Постоянную отметку подготовки не снимаем, в том числе между попытками.
pub(super) fn publish_preparation(data: &Path, identity: (u64, u64), id: Uuid) -> io::Result<()> {
    let data = data_root(data, identity)?;
    let root = child(&data, "executions")?;
    check(!marked(&data, &id.to_string())?)?;
    let receipts = persist(&data, &receipt(id, 0))?;
    let temporary = format!(".new-{}", Uuid::now_v7());
    mkdirat(&receipts, temporary.as_str(), Mode::from_raw_mode(0o700))?;
    let dir = child(&receipts, &temporary)?;
    nofollow::create_file(&dir, ATTEMPT)?;
    let key = witness(id, &dir)?;
    linkat(&dir, ATTEMPT, &receipts, key.as_str(), AtFlags::empty())?;
    nofollow::sync_dir(&dir)?;
    nofollow::sync_dir(&receipts)?;
    renameat_with(
        &receipts,
        temporary.as_str(),
        &root,
        id.to_string().as_str(),
        RenameFlags::NOREPLACE,
    )?;
    nofollow::sync_dir(&root)?;
    nofollow::sync_dir(&receipts)?;
    Ok(())
}

fn matches_attempt(receipts: &OwnedFd, dir: &OwnedFd, id: Uuid) -> io::Result<bool> {
    let Some(key) = optional(
        statat(
            receipts,
            witness(id, dir)?.as_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(Into::into),
    )?
    else {
        return Ok(false);
    };
    let Some(file) = optional(statat(dir, ATTEMPT, AtFlags::SYMLINK_NOFOLLOW).map_err(Into::into))?
    else {
        return Ok(false);
    };
    Ok(
        FileType::from_raw_mode(key.st_mode) == FileType::RegularFile
            && key.st_uid == rustix::process::geteuid().as_raw()
            && key.st_nlink == 2
            && key.st_size == 0
            && (key.st_dev, key.st_ino) == (file.st_dev, file.st_ino),
    )
}

// После освобождения исполнения отметка по-прежнему требует свидетельства.
// Запоминаем её наличие, чтобы при исчезновении не принять каталог за старый.
fn verified_preparation(data: &OwnedFd, dir: &OwnedFd, id: Uuid) -> io::Result<bool> {
    let prepared = marked(data, &receipt(id, 0))?;
    if prepared {
        check(matches_attempt(&child(data, RECEIPTS)?, dir, id)?)?;
    }
    Ok(prepared)
}

pub(super) struct Batch {
    data: OwnedFd,
    root: OwnedFd,
    name: String,
    bin: OwnedFd,
    id: Uuid,
    marker: String,
}

impl Batch {
    pub(super) fn purge(self) -> io::Result<()> {
        check(inode(&child(&self.root, &self.name)?)? == inode(&self.bin)?)?;
        same(Some(&child(&self.data, "executions")?), Some(&self.root))?;
        let mut entries = Dir::read_from(&self.bin)?;
        while let Some(entry) = entries.read() {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let dir = directory(&self.bin, name)?;
            check(name.to_bytes() == inode(&dir)?.to_string().as_bytes())?;
            nofollow::sync_dir(&self.bin)?;
            nofollow::sync_dir(&self.root)?;
            let receipts = persist(&self.data, &self.marker)?;
            // Отделённый inode ещё занят: новая подготовка не может получить
            // его имя свидетельства. После сброса повтор уже не требует ссылки.
            if matches_attempt(&receipts, &dir, self.id)? {
                unlinkat(
                    &receipts,
                    witness(self.id, &dir)?.as_str(),
                    AtFlags::empty(),
                )?;
                nofollow::sync_dir(&receipts)?;
            }
            empty(&dir, 0)?;
            check(inode(&directory(&self.bin, name)?)? == inode(&dir)?)?;
            unlinkat(&self.bin, name, AtFlags::REMOVEDIR)?;
        }
        check(inode(&child(&self.root, &self.name)?)? == inode(&self.bin)?)?;
        unlinkat(&self.root, self.name.as_str(), AtFlags::REMOVEDIR)?;
        Ok(())
    }
}

pub(super) fn resume(
    data: &Path,
    identity: (u64, u64),
    id: Uuid,
    generation: u64,
) -> io::Result<Option<Batch>> {
    let data = data_root(data, identity)?;
    let Some(root) = optional(child(&data, "executions"))? else {
        return Ok(None);
    };
    let name = bin_name(id, generation);
    let Some(bin) = optional(child(&root, &name))? else {
        return Ok(None);
    };
    check(fstat(&bin)?.st_mode & 0o077 == 0)?;
    Ok(Some(Batch {
        data,
        root,
        name,
        bin,
        id,
        marker: receipt(id, generation),
    }))
}

fn stage(
    data: OwnedFd,
    root: OwnedFd,
    dir: OwnedFd,
    id: Uuid,
    generation: u64,
    prepared: bool,
) -> io::Result<Batch> {
    same(Some(&child(&data, "executions")?), Some(&root))?;
    let name = bin_name(id, generation);
    let source = id.to_string();
    let target = inode(&dir)?.to_string();
    let attempt = generation == 0 && prepared;
    let verify = || -> io::Result<()> {
        check(inode(&child(&root, &source)?)? == inode(&dir)?)?;
        check(!marked(&data, &source)?)?;
        check(verified_preparation(&data, &dir, id)? == prepared)
    };
    verify()?;
    // В корзине подготовки каждая попытка занимает отдельный inode. Единственная
    // фоновая уборка может успеть убрать пустую корзину перед renameat.
    let detach = || -> io::Result<OwnedFd> {
        match mkdirat(&root, name.as_str(), Mode::from_raw_mode(0o700)) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) if attempt => {}
            Err(error) => return Err(error.into()),
        }
        let bin = child(&root, &name)?;
        check(fstat(&bin)?.st_mode & 0o077 == 0)?;
        verify()?;
        renameat_with(
            &root,
            source.as_str(),
            &bin,
            target.as_str(),
            RenameFlags::NOREPLACE,
        )?;
        Ok(bin)
    };
    let bin = match detach() {
        Err(error) if attempt && error.kind() == io::ErrorKind::NotFound => detach()?,
        result => result?,
    };
    // Обход ранее созданной корзины мог уже удалить эту запись. Открытый
    // дескриптор отличает её удаление от перемещения или подмены имени.
    match optional(child(&bin, &target))? {
        Some(moved) => same(Some(&moved), Some(&dir))?,
        None => check(attempt && fstat(&dir)?.st_nlink == 0)?,
    }
    Ok(Batch {
        data,
        root,
        name,
        bin,
        id,
        marker: receipt(id, generation),
    })
}

/// Открытый inode не может достаться новому сокету до конца проверки.
struct Socket {
    parent: OwnedFd,
    name: String,
    file: OwnedFd,
}

impl Socket {
    fn open(parent: &OwnedFd, name: String) -> io::Result<Option<Self>> {
        let Some(file) = optional(
            openat(
                parent,
                name.as_str(),
                OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(Into::into),
        )?
        else {
            return Ok(None);
        };
        owned(&file)?;
        check(
            FileType::from_raw_mode(fstat(&file)?.st_mode) == FileType::Socket
                && mount(parent)? == mount(&file)?,
        )?;
        Ok(Some(Self {
            parent: parent.try_clone()?,
            name,
            file,
        }))
    }

    async fn refused(&self) -> bool {
        let path = format!("/proc/self/fd/{}/{}", self.parent.as_raw_fd(), self.name);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            tokio::net::UnixStream::connect(path),
        )
        .await;
        matches!(result, Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionRefused)
    }

    fn remove(&self) -> io::Result<()> {
        check(
            statat(&self.parent, self.name.as_str(), AtFlags::SYMLINK_NOFOLLOW)?.st_ino
                == inode(&self.file)?,
        )?;
        unlinkat(&self.parent, self.name.as_str(), AtFlags::empty())?;
        Ok(())
    }
}

// Сопровождение сначала слушает на временном имени, затем публикует сокет.
fn sockets(parent: Option<&OwnedFd>, stem: &str) -> io::Result<Vec<Socket>> {
    let mut found = Vec::new();
    if let Some(parent) = parent {
        for extension in ["sock", "tmp"] {
            if let Some(socket) = Socket::open(parent, format!("{stem}.{extension}"))? {
                found.push(socket);
            }
        }
    }
    Ok(found)
}

fn external_sockets(runtime: Option<&Path>, id: Uuid) -> io::Result<Vec<Socket>> {
    if let Some(runtime) = runtime
        && let Some(base) = optional(nofollow::open_dir(runtime).map_err(Into::into))?
        && let Some(parent) = optional(child(&base, "canterlot"))?
    {
        return sockets(Some(&parent), &id.to_string());
    }
    Ok(Vec::new())
}

fn same_sockets(current: &[Socket], saved: &[Socket]) -> io::Result<()> {
    check(current.len() == saved.len())?;
    for (a, b) in current.iter().zip(saved) {
        check(a.name == b.name)?;
        same(Some(&a.parent), Some(&b.parent))?;
        same(Some(&a.file), Some(&b.file))?;
    }
    Ok(())
}

fn same(a: Option<&OwnedFd>, b: Option<&OwnedFd>) -> io::Result<()> {
    match (a, b) {
        (Some(a), Some(b)) => check(inode(a)? == inode(b)? && mount(a)? == mount(b)?),
        (None, None) => Ok(()),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}

pub(super) struct Candidate {
    pending: Option<Batch>,
    root: Option<OwnedFd>,
    external: Vec<Socket>,
    inner: Vec<Socket>,
    dir: Option<OwnedFd>,
    prepared: bool,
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
        // Повтор не открывает старое имя и не проверяет сокеты его нового владельца.
        if let Some(batch) = resume(data, identity, id, record.generation)? {
            return Ok(Some(Self {
                pending: Some(batch),
                root: None,
                dir: None,
                prepared: false,
                external: Vec::new(),
                inner: Vec::new(),
                id,
                generation: record.generation,
                runtime,
            }));
        }
        if marked(&data_root(data, identity)?, &id.to_string())? {
            return Ok(None);
        }
        let mut candidate = Self::capture(data, identity, runtime, id)?;
        candidate.generation = record.generation;
        if candidate.dir.is_none() && candidate.external.is_empty() {
            return Ok(None);
        }
        if let Some(fd) = &candidate.dir {
            // Отсутствие спецификации после старой частичной уборки не позволяет
            // отличить остаток от подмены. Путь задаёт конфигурация, не спецификация.
            let file = nofollow::open_file(fd, "spec.toml")?;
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
        Ok(Some(candidate))
    }

    pub(super) fn capture(
        data: &Path,
        identity: (u64, u64),
        runtime: Option<PathBuf>,
        id: Uuid,
    ) -> io::Result<Self> {
        let base = data_root(data, identity)?;
        let root = optional(child(&base, "executions"))?;
        let dir = execution(root.as_ref(), id)?;
        let prepared = if let Some(fd) = &dir {
            check(
                procfs::find_supervisor(&data.join("executions").join(id.to_string())).is_none(),
            )?;
            verified_preparation(&base, fd, id)?
        } else {
            false
        };
        Ok(Self {
            pending: None,
            external: external_sockets(runtime.as_deref(), id)?,
            inner: sockets(dir.as_ref(), "ipc")?,
            root,
            dir,
            prepared,
            id,
            generation: 0,
            runtime,
        })
    }

    /// Проверка доступности всегда вне хранилища и блокировки регистрации.
    /// Таймаут и неоднозначный результат оставляют каталог до следующей уборки.
    pub(super) async fn probe(self) -> io::Result<Checked> {
        for socket in [&self.inner, &self.external].into_iter().flatten() {
            check(socket.refused().await)?;
        }
        Ok(Checked(self))
    }
}

fn execution(root: Option<&OwnedFd>, id: Uuid) -> io::Result<Option<OwnedFd>> {
    root.map(|fd| optional(child(fd, &id.to_string())))
        .transpose()
        .map(Option::flatten)
}

pub(super) struct Checked(Candidate);

impl Checked {
    fn verify(&self, data: &Path, identity: (u64, u64)) -> io::Result<()> {
        let saved = &self.0;
        let current = optional(child(&data_root(data, identity)?, "executions"))?;
        same(current.as_ref(), saved.root.as_ref())?;
        let now = execution(current.as_ref(), saved.id)?;
        same(now.as_ref(), saved.dir.as_ref())?;
        same_sockets(&sockets(now.as_ref(), "ipc")?, &saved.inner)?;
        same_sockets(
            &external_sockets(saved.runtime.as_deref(), saved.id)?,
            &saved.external,
        )
    }

    pub(super) fn remove_orphan(self, data: &Path, identity: (u64, u64)) -> io::Result<()> {
        self.verify(data, identity)?;
        check(self.0.dir.is_none())?;
        for socket in self.0.external {
            socket.remove()?;
        }
        Ok(())
    }

    pub(super) fn claim(
        self,
        data: &Path,
        identity: (u64, u64),
        record: &Ownership,
    ) -> io::Result<Option<Batch>> {
        let saved = &self.0;
        check(
            saved.generation != 0
                && saved.generation == record.generation
                && record.execution_id == saved.id.to_string()
                && record.phase == OwnershipPhase::Released as i32
                && procfs::exited(record.supervisor_pid, record.supervisor_start_ticks),
        )?;
        if self.0.pending.is_some() {
            return Ok(self.0.pending);
        }
        self.verify(data, identity)?;
        let saved = self.0;
        let base = data_root(data, identity)?;
        check(!marked(&base, &saved.id.to_string())?)?;
        if let Some(dir) = &saved.dir {
            check(verified_preparation(&base, dir, saved.id)? == saved.prepared)?;
        }
        for socket in saved.external {
            socket.remove()?;
        }
        let Some(root) = saved.root else {
            return Ok(None);
        };
        if let Some(dir) = saved.dir {
            stage(
                data_root(data, identity)?,
                root,
                dir,
                saved.id,
                saved.generation,
                saved.prepared,
            )
            .map(Some)
        } else {
            Ok(None)
        }
    }

    pub(super) fn stale(
        self,
        data: &Path,
        identity: (u64, u64),
        expected: u64,
        age: Duration,
        now: SystemTime,
    ) -> io::Result<Option<Batch>> {
        self.verify(data, identity)?;
        let saved = self.0;
        let (Some(root), Some(dir)) = (saved.root, saved.dir) else {
            return Ok(None);
        };
        let meta = File::from(dir.try_clone()?).metadata()?;
        if saved.generation != 0
            || meta.ino() != expected
            || !now
                .duration_since(meta.modified()?)
                .is_ok_and(|elapsed| elapsed > age)
        {
            return Ok(None);
        }
        stage(
            data_root(data, identity)?,
            root,
            dir,
            saved.id,
            0,
            saved.prepared,
        )
        .map(Some)
    }
}
