//! Допуск к базе OpenCode. Обычные процессы совместимы между собой, нативные
//! только с тем же закреплением. Короткий flock сериализует запись, а не чаты.
//! Между резервом и публикацией PID нет await. При потере процесса в этом окне
//! неопределённая запись закрывает доступ до перезагрузки машины.

use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Write as _},
    os::fd::OwnedFd,
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    path::Path,
};

use rustix::fs::{Mode, OFlags, openat};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    containment::start_ticks,
    go_profiles::{current_boot_id, guard_process_proven_dead},
    machine::nofollow,
};

const STATE: &str = ".canterlot-access-v1";
pub(super) const BUSY: &str = "opencode_database_busy";

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Access {
    Ordinary,
    Native(Uuid, Uuid),
}

impl Access {
    pub(super) fn native(id: &str, revision: &str) -> io::Result<Self> {
        Ok(Self::Native(
            id.parse().map_err(|_| busy())?,
            revision.parse().map_err(|_| busy())?,
        ))
    }
}

fn busy() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, BUSY)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    id: Uuid,
    access: Access,
    process: Option<(u32, u64)>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    boot: Uuid,
    records: Vec<Record>,
}

struct Locked<'a> {
    dir: &'a OwnedFd,
    _lock: File,
    state: State,
}

impl<'a> Locked<'a> {
    fn open(dir: &'a OwnedFd) -> io::Result<Self> {
        let lock = File::from(openat(
            dir,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        lock.lock()?;
        let uid = rustix::process::geteuid().as_raw();
        if lock.metadata()?.uid() != uid {
            return Err(busy());
        }
        let boot = current_boot_id()
            .map_err(|_| busy())?
            .parse()
            .map_err(|_| busy())?;
        let mut state = match nofollow::open_file(dir, STATE) {
            Ok(file) => {
                let meta = file.metadata()?;
                if !meta.is_file()
                    || meta.uid() != uid
                    || meta.nlink() != 1
                    || meta.mode() & 0o077 != 0
                    || meta.len() > 1024 * 1024
                {
                    return Err(busy());
                }
                serde_json::from_reader::<_, State>(file).map_err(|_| busy())?
            }
            Err(rustix::io::Errno::NOENT) => State {
                boot,
                records: Vec::new(),
            },
            Err(error) => return Err(error.into()),
        };
        if state.boot != boot {
            state.boot = boot;
            state.records.clear();
        }
        state.records.retain(|record| {
            !record
                .process
                .is_some_and(|(pid, ticks)| guard_process_proven_dead(pid, ticks))
        });
        Ok(Self {
            dir,
            _lock: lock,
            state,
        })
    }

    fn save(&self) -> io::Result<()> {
        let tmp = format!("{STATE}.{}", Uuid::new_v4());
        let mut file = nofollow::create_file(self.dir, &tmp)?;
        file.write_all(&serde_json::to_vec(&self.state)?)?;
        file.sync_all()?;
        nofollow::rename_at(self.dir, &tmp, STATE)?;
        nofollow::sync_dir(self.dir)?;
        Ok(())
    }

    // Подтверждённая занятость отличается от запрета по неизвестной причине.
    // Проверяем всех держателей под тем же замком, что и резерв запуска.
    fn ordinary_occupancy(&self) -> bool {
        let records = &self.state.records;
        let mut ids = std::collections::HashSet::new();
        !records.is_empty()
            && records.len() < 4096
            && records.iter().all(|record| {
                record.access == Access::Ordinary
                    && !record.id.is_nil()
                    && ids.insert(record.id)
                    && record.process.is_some_and(|(pid, ticks)| {
                        ticks != 0
                            && crate::containment::stat(pid)
                                .is_ok_and(|info| !info.zombie && info.member.start_ticks == ticks)
                    })
            })
    }

    fn reserve(&mut self, access: Access, process: Option<(u32, u64)>) -> io::Result<Uuid> {
        if self.state.records.len() >= 4096
            || self
                .state
                .records
                .iter()
                .any(|r| r.process.is_none() || r.access != access)
        {
            return Err(busy());
        }
        let id = Uuid::new_v4();
        self.state.records.push(Record {
            id,
            access,
            process,
        });
        self.save()?;
        Ok(id)
    }

    fn remove(&mut self, id: Uuid) -> io::Result<()> {
        self.state.records.retain(|r| r.id != id);
        self.save()
    }
}

fn directory(data: &Path, access: Access) -> io::Result<OwnedFd> {
    let path = data.join("opencode");
    if access == Access::Ordinary {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)?;
    }
    let dir = nofollow::open_dir(&fs::canonicalize(path)?)?;
    // Ссылка на файл базы не должна уводить процесс из защищённого каталога.
    match rustix::fs::statat(&dir, "opencode.db", rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat)
            if rustix::fs::FileType::from_raw_mode(stat.st_mode)
                == rustix::fs::FileType::RegularFile
                && stat.st_nlink == 1 => {}
        Err(rustix::io::Errno::NOENT) if access == Access::Ordinary => {}
        _ => return Err(busy()),
    }
    Ok(dir)
}

fn member(pid: u32) -> io::Result<(u32, u64)> {
    let ticks = start_ticks(pid).map_err(|_| busy())?;
    if ticks == 0 {
        return Err(busy());
    }
    Ok((pid, ticks))
}

/// Удерживает место самого запуска между проверками, в том числе через
/// --version и остановку старого сервера при смене настроек.
pub(super) struct Startup {
    dir: OwnedFd,
    id: Uuid,
}

impl Startup {
    pub(super) fn new(data: &Path, access: Access) -> io::Result<Self> {
        Self::try_reserve(data, access)?.ok_or_else(busy)
    }

    // Только каталогу нужен отдельный исход для обычного занятия базы.
    // Резерв охватывает и --version (включая попадание в кеш), и serve.
    pub(super) fn try_reserve(data: &Path, access: Access) -> io::Result<Option<Self>> {
        let dir = directory(data, access)?;
        let mut locked = Locked::open(&dir)?;
        if matches!(access, Access::Native(..)) && locked.ordinary_occupancy() {
            return Ok(None);
        }
        let id = locked.reserve(access, Some(member(std::process::id())?))?;
        drop(locked);
        Ok(Some(Self { dir, id }))
    }

    pub(super) fn intact(&self, access: Access) -> bool {
        Locked::open(&self.dir).is_ok_and(|locked| {
            locked.state.records.iter().any(|r| r.id == self.id)
                && locked
                    .state
                    .records
                    .iter()
                    .all(|r| r.access == access && r.process.is_some())
        })
    }
}

impl Drop for Startup {
    fn drop(&mut self) {
        // Удаляется только допуск вызывающего. У каждого ребёнка своя запись.
        let _ = Locked::open(&self.dir).and_then(|mut lock| lock.remove(self.id));
    }
}

pub(super) fn spawn<T>(
    env: &[(OsString, OsString)],
    access: Option<Access>,
    launch: impl FnOnce() -> io::Result<T>,
    pid: impl FnOnce(&T) -> Option<u32>,
) -> io::Result<T> {
    let Some(access) = access else {
        return launch();
    };
    let Some((_, data)) = env.iter().rev().find(|(k, _)| k == "XDG_DATA_HOME") else {
        // Низкоуровневые пробы без DataLayout не обращаются к базе воркера.
        return if env.is_empty() {
            launch()
        } else {
            Err(busy())
        };
    };
    let dir = directory(Path::new(data), access)?;
    let mut lock = Locked::open(&dir)?;
    let id = lock.reserve(access, None)?;
    let child = match launch() {
        Ok(child) => child,
        Err(error) => {
            // Отказ exec до создания процесса. Ошибку сборки хендла Tokio
            // после запуска за такой отказ не принимаем.
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::ExecutableFileBusy
            ) {
                lock.remove(id)?;
            }
            return Err(error);
        }
    };
    let process = member(pid(&child).ok_or_else(busy)?)?;
    lock.state.records.last_mut().ok_or_else(busy)?.process = Some(process);
    lock.save()?;
    Ok(child)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn compatible_access_survives_startup_and_orphan_until_verified_exit() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let db = data.join("opencode");
        fs::create_dir_all(&db).unwrap();
        fs::write(db.join("opencode.db"), "fixture").unwrap();
        let native = Access::Native(Uuid::new_v4(), Uuid::new_v4());
        let ordinary = || Startup::new(&data, Access::Ordinary);
        let startup = Startup::new(&data, native).unwrap();
        assert!(ordinary().is_err());
        let env = [("XDG_DATA_HOME".into(), data.clone().into_os_string())];
        let mut child = spawn(
            &env,
            Some(native),
            || {
                Command::new("/bin/cat")
                    .env_clear()
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .spawn()
            },
            |child| Some(child.id()),
        )
        .unwrap();
        drop(startup);
        // Новый владелец видит оставшегося ребёнка без хендла прежнего запуска.
        assert!(ordinary().is_err());
        assert!(Startup::new(&data, native).is_ok());
        assert!(Startup::new(&data, Access::Native(Uuid::new_v4(), Uuid::new_v4())).is_err());
        drop(child.stdin.take());
        child.wait().unwrap();
        let _first = ordinary().unwrap();
        let _second = ordinary().unwrap();
        assert!(Startup::new(&data, native).is_err());
    }

    #[test]
    fn only_a_proven_ordinary_holder_suspends_catalog_approval() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path();
        let ordinary = Startup::new(data, Access::Ordinary).unwrap();
        let db = data.join("opencode/opencode.db");
        fs::write(&db, "fixture").unwrap();
        let access = Access::Native(Uuid::new_v4(), Uuid::new_v4());
        let probe = || Startup::try_reserve(data, access);
        assert!(probe().unwrap().is_none());
        let change = |process| {
            let mut lock = Locked::open(&ordinary.dir).unwrap();
            lock.state.records[0].process = process;
            lock.save().unwrap();
        };
        change(Some((std::process::id(), 0)));
        assert!(probe().is_err());
        change(None);
        assert!(probe().is_err());
        drop(ordinary);
        let startup = probe().unwrap().unwrap();
        assert!(startup.intact(access));
        assert!(
            Startup::try_reserve(data, Access::Native(Uuid::new_v4(), Uuid::new_v4())).is_err()
        );
        drop(startup);
        let _ordinary = Startup::new(data, Access::Ordinary).unwrap();
        fs::hard_link(&db, data.join("alias")).unwrap();
        assert!(probe().is_err());
    }

    #[test]
    fn ambiguous_creation_or_invalid_record_is_never_an_exit() {
        let root = tempfile::tempdir().unwrap();
        let env = [("XDG_DATA_HOME".into(), root.path().as_os_str().to_owned())];
        let result = spawn::<()>(
            &env,
            Some(Access::Ordinary),
            || Err(io::Error::other("handle unavailable")),
            |_| None,
        );
        assert!(result.is_err());
        assert!(Startup::new(root.path(), Access::Ordinary).is_err());
        fs::write(root.path().join("opencode").join(STATE), b"{").unwrap();
        assert!(Startup::new(root.path(), Access::Ordinary).is_err());
    }
}
