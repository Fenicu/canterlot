//! Каталог состояния попытки: `<data_dir>/jobs/<job_id>/<attempt>/`.
//!
//! Каждая попытка — каталог с маленькими файлами, которые пишутся атомарно (временный файл
//! и переименование). Состояние читается с диска на каждом шаге, поэтому перезапуск воркера
//! ничего не теряет: по каталогу видно, как далеко ушла попытка.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read as _, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::containment::{ContainmentError, Member, Stat};

/// Обход `/proc`; отдельным типом, чтобы тест мог подставить отказавший.
pub(crate) type ProcessTable = fn() -> Result<HashMap<u32, Stat>, ContainmentError>;

/// Подкоманда воркера, которая ведёт одну попытку.
pub const SHIM_ARG: &str = "job-shim";
/// Отличает саму оболочку от её хранителя (`shim::keep`).
pub const SHIM_KEPT_ARG: &str = "--kept";

pub const SPEC: &str = "spec.json";
/// Номер и время старта процесса-лидера сессии; пишется до запуска команды.
pub const PID: &str = "pid";
/// Номер, время старта и загрузка хранителя (`shim::keep`); пишет сам хранитель до запуска
/// оболочки.
pub const KEEPER: &str = "keeper";
/// Попытка встала в строгую очередь аренды.
pub const LEASE_WAIT: &str = "lease_wait";
/// Команда пользователя запущена: миллисекунды UNIX.
pub const STARTED: &str = "started";
/// Код выхода команды и время выхода; пишется через временный файл и переименование.
pub const EXIT_CODE: &str = "exit_code";
/// Отмена, сохранённая раньше всего прочего.
pub const CANCEL: &str = "cancel";
/// Воркер решил, что эта попытка не должна запускаться (прерванный запуск, отмена до `pid`).
pub const ABANDONED: &str = "abandoned";
/// Итог, записанный воркером перед фактом `JobFinished`.
pub const RESULT: &str = "result.json";
/// Факты, уже записанные в журнал, и загрузка журнала.
pub const EMITTED: &str = "emitted.json";
pub const UPLOADED: &str = "uploaded";
pub const LOG_GZ: &str = "log.gz";
pub const SHIM_LOG: &str = "shim.log";
/// Оболочка после выдачи аренды не признала рабочий каталог: команда не запускалась.
pub const WORKDIR_REFUSED: &str = "workdir_refused";
/// Попытку обрывает остановка контейнера: итог — `machine_shutdown`, даже если записать его
/// успеет только следующий запуск воркера.
pub const MACHINE_SHUTDOWN: &str = "machine_shutdown";
/// Замок запуска: под ним оболочка делает последнюю проверку отмены и создаёт процесс команды,
/// а воркер сохраняет отмену. Так сохранённая отмена либо видна до запуска, либо приходит
/// после того, как процесс уже есть и его группу можно убрать.
pub const START_LOCK: &str = "start.lock";

pub fn jobs_root(data_dir: &Path) -> PathBuf {
    data_dir.join("jobs")
}

/// Идентификатор попытки превращается в путь только через разбор UUID: ни `..`, ни
/// разделителей в нём быть не может.
pub fn canonical_job_id(raw: &str) -> Option<String> {
    Uuid::parse_str(raw).ok().map(|id| id.to_string())
}

pub fn job_dir(data_dir: &Path, job_id: &str) -> PathBuf {
    jobs_root(data_dir).join(job_id)
}

pub fn attempt_dir(data_dir: &Path, job_id: &str, attempt: u32) -> PathBuf {
    job_dir(data_dir, job_id).join(attempt.to_string())
}

/// Отмена, пришедшая раньше команды запуска: каталога попытки ещё нет.
pub fn early_cancel_path(data_dir: &Path, job_id: &str, attempt: u32) -> PathBuf {
    job_dir(data_dir, job_id).join(format!("cancel.{attempt}"))
}

pub fn now_ms() -> u64 {
    crate::machine::now_ms()
}

/// Что нужно оболочке попытки; воркер пишет это один раз после захвата каталога.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Spec {
    pub job_id: String,
    pub attempt: u32,
    pub command_id: String,
    pub dispatch_attempt: u32,
    pub workdir: String,
    /// Корни, внутри которых должен лежать рабочий каталог; оболочка проверяет его заново
    /// после выдачи аренды. Пустой список (описание без поля) отказывает любому каталогу.
    #[serde(default)]
    pub allowed_roots: Vec<PathBuf>,
    pub shell: String,
    /// Полное окружение команды, уже собранное воркером: оболочка берёт только его.
    pub env: Vec<(String, String)>,
    pub timeout_seconds: u32,
    /// `none`, `build` или `gate`.
    pub lease: String,
    pub lease_socket: Option<PathBuf>,
    pub log_max_bytes: u64,
    pub label: String,
}

/// Итог попытки: пишется до факта, поэтому перезапуск воркера не теряет решение.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Finished {
    pub outcome: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub log_bytes: u64,
    pub truncated: bool,
    pub finished_at_ms: u64,
}

/// Какие факты уже в журнале. Запись идёт после добавления факта: при сбое между ними факт
/// повторится, а хаб применяет факты монотонно.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Emitted {
    #[serde(default)]
    pub dispatched: bool,
    #[serde(default)]
    pub waiting_lease: bool,
    #[serde(default)]
    pub started: bool,
    #[serde(default)]
    pub finished: bool,
}

/// Запись файла целиком: временный файл, `sync`, переименование.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let temporary = path.with_file_name(format!(".{name}.tmp"));
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    fs::rename(&temporary, path)?;
    if let Some(parent) = path.parent() {
        // Каталог синхронизируется ради долговечности переименования; сбой не фатален.
        let _ = File::open(parent).and_then(|dir| dir.sync_all());
    }
    Ok(())
}

pub fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    write_atomic(path, &serde_json::to_vec(value).map_err(io::Error::other)?)
}

pub fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Верхние границы файлов свидетельств для путей обслуживания. Спецификация несёт
/// сериализованные команду/окружение/корни в пределах сообщения воркера, результат и
/// отметка фактов малы, а файл личности процесса — несколько десятков байт.
pub(crate) const MAX_SPEC_EVIDENCE_BYTES: u64 = 8 * 1024 * 1024;
pub(crate) const MAX_RESULT_EVIDENCE_BYTES: u64 = 64 * 1024;
pub(crate) const MAX_EMITTED_EVIDENCE_BYTES: u64 = 4 * 1024;
pub(crate) const MAX_IDENTITY_EVIDENCE_BYTES: u64 = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EvidenceInvalid;

/// Читает обычный файл не длиннее `limit` байт: не идёт по ссылке, не открывает
/// FIFO/каталоги, не выделяет память по заявленному размеру и ограничивает само
/// чтение, даже если файл растёт во время чтения. `Ok(None)` — файла нет.
pub(crate) fn read_bounded(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, EvidenceInvalid> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(EvidenceInvalid),
    };
    let metadata = file.metadata().map_err(|_| EvidenceInvalid)?;
    if !metadata.file_type().is_file() || metadata.len() > limit {
        return Err(EvidenceInvalid);
    }
    let mut bytes = Vec::new();
    let mut limited = (&mut file).take(limit.saturating_add(1));
    limited
        .read_to_end(&mut bytes)
        .map_err(|_| EvidenceInvalid)?;
    if bytes.len() as u64 > limit {
        return Err(EvidenceInvalid);
    }
    Ok(Some(bytes))
}

pub(crate) fn read_json_bounded<T: for<'de> Deserialize<'de>>(
    path: &Path,
    limit: u64,
) -> Result<Option<T>, EvidenceInvalid> {
    let Some(bytes) = read_bounded(path, limit)? else {
        return Ok(None);
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| EvidenceInvalid)
}

pub(crate) fn read_leader_bounded(dir: &Path) -> Result<Option<Leader>, EvidenceInvalid> {
    let Some(bytes) = read_bounded(&dir.join(PID), MAX_IDENTITY_EVIDENCE_BYTES)? else {
        return Ok(None);
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| EvidenceInvalid)?;
    let mut parts = text.split_whitespace();
    let pid = parts
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or(EvidenceInvalid)?;
    let start_ticks = parts
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or(EvidenceInvalid)?;
    Ok(Some(Leader { pid, start_ticks }))
}

/// Метка без содержимого, созданная атомарно: повтор — не ошибка.
pub fn touch(path: &Path) -> io::Result<()> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

/// `pid` и время старта лидера сессии.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Leader {
    pub pid: u32,
    pub start_ticks: u64,
}

pub fn write_keeper(dir: &Path, keeper: Leader) -> io::Result<()> {
    write_identity(&dir.join(KEEPER), keeper)
}

/// Третьим полем идёт `boot_id` загрузки: после перезагрузки номер и даже время старта
/// лидера могут совпасть с чужим процессом, а загрузка уже другая.
pub fn write_leader(dir: &Path, leader: Leader) -> io::Result<()> {
    write_identity(&dir.join(PID), leader)
}

fn write_identity(path: &Path, process: Leader) -> io::Result<()> {
    let boot = current_boot().unwrap_or_default();
    write_atomic(
        path,
        format!("{} {} {boot}\n", process.pid, process.start_ticks).as_bytes(),
    )
}

fn current_boot() -> Option<String> {
    let text = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(text.trim().to_owned()).filter(|boot| !boot.is_empty())
}

/// Файл `pid` записан в другой загрузке машины: ни одного процесса попытки уже нет, а её
/// номера могли достаться чужим. Файл без `boot_id` (оболочка старого выпуска) считается
/// текущей загрузкой, как раньше.
pub fn of_previous_boot(dir: &Path) -> bool {
    let Ok(text) = fs::read_to_string(dir.join(PID)) else {
        return false;
    };
    match (text.split_whitespace().nth(2), current_boot()) {
        (Some(recorded), Some(current)) => recorded != current,
        _ => false,
    }
}

pub fn read_leader(dir: &Path) -> Option<Leader> {
    let text = fs::read_to_string(dir.join(PID)).ok()?;
    let mut parts = text.split_whitespace();
    Some(Leader {
        pid: parts.next()?.parse().ok()?,
        start_ticks: parts.next()?.parse().ok()?,
    })
}

/// Код выхода и время, когда он записан.
pub fn read_exit(dir: &Path) -> Option<(i32, u64)> {
    let text = fs::read_to_string(dir.join(EXIT_CODE)).ok()?;
    let mut parts = text.split_whitespace();
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

pub fn read_started(dir: &Path) -> Option<u64> {
    fs::read_to_string(dir.join(STARTED))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Замок запуска попытки; снимается при закрытии файла.
pub struct StartLock {
    _file: File,
}

impl StartLock {
    /// Ждёт замок: его держат только на время проверки и создания процесса.
    pub fn acquire(dir: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join(START_LOCK))?;
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
            .map_err(io::Error::from)?;
        Ok(Self { _file: file })
    }
}

/// Сохраняет отмену под замком запуска: к моменту возврата оболочка либо уже создала процесс
/// (группу убирает наблюдатель), либо увидит отмену в последней проверке и ничего не создаст.
pub fn persist_cancel(attempt: &Path) -> io::Result<()> {
    let _lock = StartLock::acquire(attempt)?;
    touch(&attempt.join(CANCEL))
}

pub fn cancel_requested(data_dir: &Path, job_id: &str, attempt: u32) -> bool {
    attempt_dir(data_dir, job_id, attempt).join(CANCEL).exists()
        || early_cancel_path(data_dir, job_id, attempt).exists()
}

/// Когда отмена принята, в миллисекундах UNIX: время создания самой ранней из её отметок.
/// Отметка пишется один раз и больше не трогается, поэтому её время не сдвигается.
pub fn cancel_accepted_ms(data_dir: &Path, job_id: &str, attempt: u32) -> Option<u64> {
    [
        attempt_dir(data_dir, job_id, attempt).join(CANCEL),
        early_cancel_path(data_dir, job_id, attempt),
    ]
    .iter()
    .filter_map(|path| fs::metadata(path).and_then(|meta| meta.modified()).ok())
    .map(|at| {
        at.duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_millis() as u64)
    })
    .min()
}

/// Процесс жив и это тот же самый процесс: совпадают pid и время старта, он не зомби.
pub fn is_same_process(leader: Leader) -> bool {
    crate::containment::start_ticks(leader.pid).is_ok_and(|ticks| ticks == leader.start_ticks)
        && !is_zombie(leader.pid)
}

fn is_zombie(pid: u32) -> bool {
    crate::containment::read_stat(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|text| {
            text.rfind(')')
                .and_then(|end| text[end + 1..].split_whitespace().next().map(str::to_owned))
        })
        .is_some_and(|state| state == "Z" || state == "X")
}

/// Кто в сессии попытки.
#[derive(Debug, Default)]
pub struct SessionMembers {
    /// Участники с доказанной принадлежностью: им можно слать сигнал.
    pub members: Vec<Member>,
    /// В сессии есть живые процессы, чьи они — неизвестно. Это не пустота.
    pub ambiguous: bool,
}

/// Участники сессии лидера: сам лидер и всё, что он порождал и не вышло из сессии.
/// Пока процесс лидера виден, это его сессия. Без него номера сессии мало: освободившийся
/// номер мог получить чужой лидер и тоже уйти, поэтому доказательство — родство с
/// записанным хранителем этой попытки (`shim::keep`) или с участником, опознанным раньше.
/// Ошибка — обход не удался: решать по такому ответу нельзя.
pub fn session_members(leader: Leader, attempt: &Path) -> Result<SessionMembers, ContainmentError> {
    members_in(
        leader,
        attempt,
        &HashSet::new(),
        crate::containment::process_table,
    )
}

/// То же по заданному обходу `/proc`; `verified` — опознанные прежними обходами.
pub(crate) fn members_in(
    leader: Leader,
    attempt: &Path,
    verified: &HashSet<Member>,
    table: ProcessTable,
) -> Result<SessionMembers, ContainmentError> {
    let mut found = SessionMembers::default();
    // pid 1 в контейнере — docker-init, лидер сессии всех его процессов: сигнал туда
    // убил бы весь контейнер вместе с гейтом. Нули и единица не могут быть лидером
    // попытки, какой бы ни был записан в pid-файле номер.
    if leader.pid <= 1 {
        return Ok(found);
    }
    // Оболочка попытки всегда уходит в свою сессию через setsid, поэтому сессия
    // самого воркера — чужая, даже если pid-файл указывает ровно на неё.
    let own_sid = rustix::process::getsid(None)
        .map_err(io::Error::from)?
        .as_raw_pid() as u32;
    if leader.pid == own_sid {
        return Ok(found);
    }
    let table = table()?;
    let held = table.get(&leader.pid);
    // Номер уже принадлежит другому процессу: сессия с этим номером — его, а не попытки.
    if held.is_some_and(|stat| stat.member.start_ticks != leader.start_ticks) {
        return Ok(found);
    }
    let own_pid = std::process::id();
    let keeper = read_keeper(attempt);
    for (pid, stat) in &table {
        if stat.zombie || stat.session != leader.pid || *pid == own_pid {
            continue;
        }
        if held.is_some() || proven(stat, keeper.as_ref(), verified, &table) {
            found.members.push(stat.member.clone());
        } else {
            found.ambiguous = true;
        }
    }
    Ok(found)
}

/// Участник опознан раньше, либо среди его предков опознанный участник или записанный
/// хранитель попытки. Хранитель держит `PR_SET_CHILD_SUBREAPER` и не выходит, пока жив хоть
/// один потомок, поэтому осиротевшие процессы команды остаются под ним. Предок, ушедший
/// посреди обхода, обрывает цепочку: участник пока неизвестен, решит следующий обход.
fn proven(
    member: &Stat,
    keeper: Option<&Member>,
    verified: &HashSet<Member>,
    table: &HashMap<u32, Stat>,
) -> bool {
    if verified.contains(&member.member) {
        return true;
    }
    let mut parent = member.parent;
    let mut seen = HashSet::new();
    while parent > 1 && seen.insert(parent) {
        let Some(info) = table.get(&parent) else {
            return false;
        };
        if verified.contains(&info.member) || keeper == Some(&info.member) {
            return true;
        }
        parent = info.parent;
    }
    false
}

/// Хранитель из записи этой загрузки. Командной строке доверять нельзя: её может показать
/// любой процесс, поэтому попытка без записи (прежний выпуск) хранителя не имеет.
fn read_keeper(attempt: &Path) -> Option<Member> {
    let text = fs::read_to_string(attempt.join(KEEPER)).ok()?;
    let mut parts = text.split_whitespace();
    let pid = parts.next()?.parse().ok()?;
    let start_ticks = parts.next()?.parse().ok()?;
    (parts.next()? == current_boot()?).then_some(Member { pid, start_ticks })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
    };

    /// Убивает потомка и ждёт его даже при упавшей проверке.
    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn members_of(leader: Leader, attempt: &Path) -> Vec<Member> {
        session_members(leader, attempt).unwrap().members
    }

    /// Запускает лидера своей сессии: строка из канала означает, что `setsid` уже выполнен.
    fn spawn_session_leader() -> ChildGuard {
        let mut child = ChildGuard(
            Command::new("setsid")
                .args(["sh", "-c", "echo ready; exec sleep 600"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut line = String::new();
        BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "ready");
        child
    }

    #[test]
    fn ids_become_paths_only_through_uuid_parsing() {
        let id = Uuid::now_v7().to_string();
        assert_eq!(canonical_job_id(&id), Some(id.clone()));
        assert_eq!(
            canonical_job_id(&id.to_uppercase()),
            Some(id),
            "case is normalised"
        );
        for bad in ["", "..", "../x", "a/b", "not-a-uuid", "/etc"] {
            assert_eq!(canonical_job_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn atomic_write_leaves_no_temporary_and_replaces_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["file"]);
    }

    #[test]
    fn touch_is_idempotent_and_leader_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("mark")).unwrap();
        touch(&dir.path().join("mark")).unwrap();
        let leader = Leader {
            pid: 7,
            start_ticks: 99,
        };
        write_leader(dir.path(), leader).unwrap();
        assert_eq!(read_leader(dir.path()), Some(leader));
        assert!(!of_previous_boot(dir.path()), "written in this boot");
        // Оболочка старого выпуска писала два поля: такая попытка считается текущей загрузкой.
        fs::write(dir.path().join(PID), "7 99\n").unwrap();
        assert_eq!(read_leader(dir.path()), Some(leader));
        assert!(!of_previous_boot(dir.path()));
        fs::write(dir.path().join(PID), format!("7 99 {}\n", Uuid::now_v7())).unwrap();
        assert_eq!(read_leader(dir.path()), Some(leader));
        assert!(of_previous_boot(dir.path()));
        fs::write(dir.path().join(EXIT_CODE), "3 1234\n").unwrap();
        assert_eq!(read_exit(dir.path()), Some((3, 1234)));
        assert_eq!(read_exit(&dir.path().join("none")), None);
    }

    #[test]
    fn identity_needs_both_pid_and_start_time() {
        let own = std::process::id();
        let ticks = crate::containment::start_ticks(own).unwrap();
        assert!(is_same_process(Leader {
            pid: own,
            start_ticks: ticks
        }));
        assert!(!is_same_process(Leader {
            pid: own,
            start_ticks: ticks + 1
        }));
    }

    #[test]
    fn session_members_of_pid_one_is_empty() {
        // В контейнере pid 1 — docker-init и лидер сессии всего контейнера: даже верные
        // такты в подделанном pid-файле не должны превращать её в сессию попытки.
        let ticks = crate::containment::start_ticks(1).unwrap_or(1);
        assert!(
            members_of(
                Leader {
                    pid: 1,
                    start_ticks: ticks
                },
                Path::new("/none")
            )
            .is_empty(),
            "pid 1 не должен давать участников"
        );
        assert!(
            members_of(
                Leader {
                    pid: 0,
                    start_ticks: 1
                },
                Path::new("/none")
            )
            .is_empty()
        );
    }

    #[test]
    fn session_members_ignores_the_callers_own_session() {
        // Сосед по сессии самого воркера (обычный потомок без setsid) — не участник
        // попытки: в контейнере так выглядит любая команда гейта.
        let own_sid = rustix::process::getsid(None).unwrap().as_raw_pid() as u32;
        let child = ChildGuard(
            Command::new("sleep")
                .arg("600")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        assert_eq!(
            crate::containment::process_table()
                .unwrap()
                .get(&pid)
                .unwrap()
                .session,
            own_sid,
            "потомок без setsid остался в сессии теста"
        );
        assert!(
            !members_of(
                Leader {
                    pid: own_sid,
                    start_ticks: 1
                },
                Path::new("/none")
            )
            .iter()
            .any(|member| member.pid == pid),
            "сосед по сессии воркера не должен считаться участником"
        );
    }

    #[test]
    fn session_members_lists_a_leader_in_its_own_session() {
        // Обычная попытка: оболочка уходит в свою сессию, и её лидер остаётся участником.
        let child = spawn_session_leader();
        let pid = child.0.id();
        let ticks = crate::containment::start_ticks(pid).unwrap();
        let members = members_of(
            Leader {
                pid,
                start_ticks: ticks,
            },
            Path::new("/none"),
        );
        assert!(
            members.iter().any(|member| member.pid == pid),
            "лидер своей сессии — участник: {members:?}"
        );
        assert!(
            !members
                .iter()
                .any(|member| member.pid == std::process::id()),
            "сам воркер не должен быть участником"
        );
    }

    /// Своя сессия с лидером и потомком. Строка печатается после появления потомка, и
    /// уборка убивает обоих даже при упавшей проверке.
    struct Session {
        leader: ChildGuard,
        descendant: Member,
    }

    impl Session {
        fn start() -> Self {
            let mut leader = ChildGuard(
                Command::new("setsid")
                    .args(["sh", "-c", "sleep 600 & echo $!; wait"])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            let mut line = String::new();
            BufReader::new(leader.0.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            let pid = line.trim().parse().unwrap();
            let descendant = Member {
                pid,
                start_ticks: crate::containment::start_ticks(pid).unwrap(),
            };
            Self { leader, descendant }
        }

        fn leader(&self) -> Leader {
            let pid = self.leader.0.id();
            Leader {
                pid,
                start_ticks: crate::containment::start_ticks(pid).unwrap(),
            }
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            crate::containment::signal_member(&self.descendant, rustix::process::Signal::KILL);
        }
    }

    #[test]
    fn session_members_of_a_reused_leader_pid_are_empty() {
        // Номер лидера занят другим процессом (старый вышел, номер переиспользован):
        // сессия с этим номером уже чужая, и её участников убивать нельзя.
        let session = Session::start();
        let leader = session.leader();
        let members = members_of(
            Leader {
                start_ticks: leader.start_ticks + 1,
                ..leader
            },
            Path::new("/none"),
        );
        assert!(
            members.is_empty(),
            "переиспользованный номер лидера не даёт участников: {members:?}"
        );
    }

    #[test]
    fn session_members_without_a_leader_need_the_attempt_keeper() {
        // Чужая сессия пережила своего лидера, получившего освободившийся номер попытки:
        // сверить лидера не с чем, а хранителя попытки среди предков её участников нет.
        let mut session = Session::start();
        let leader = session.leader();
        session.leader.0.kill().unwrap();
        session.leader.0.wait().unwrap();
        let table = crate::containment::process_table().unwrap();
        assert_eq!(table[&session.descendant.pid].session, leader.pid);
        let found = session_members(leader, Path::new("/none")).unwrap();
        assert!(
            found.members.is_empty(),
            "участник без хранителя попытки не наш: {found:?}"
        );
        assert!(found.ambiguous, "живой участник — не пустота");
    }

    #[test]
    fn session_members_without_a_leader_are_proven_by_the_recorded_keeper() {
        // Тест сам стоит хранителем: осиротевший потомок переходит к нему.
        rustix::process::set_child_subreaper(rustix::process::Pid::from_raw(1)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let own = std::process::id();
        let keeper = Leader {
            pid: own,
            start_ticks: crate::containment::start_ticks(own).unwrap(),
        };
        write_keeper(dir.path(), keeper).unwrap();
        let mut session = Session::start();
        let leader = session.leader();
        session.leader.0.kill().unwrap();
        session.leader.0.wait().unwrap();
        let found = session_members(leader, dir.path()).unwrap();
        assert_eq!(found.members, [session.descendant.clone()]);
        assert!(!found.ambiguous);
        // Тот же номер с другим временем старта — уже не хранитель.
        write_keeper(
            dir.path(),
            Leader {
                start_ticks: keeper.start_ticks + 1,
                ..keeper
            },
        )
        .unwrap();
        let found = session_members(leader, dir.path()).unwrap();
        assert!(found.members.is_empty() && found.ambiguous, "{found:?}");
    }

    #[test]
    fn a_keeper_lookalike_by_command_line_is_not_trusted() {
        // Командную строку `… job-shim <каталог>` может показать любой процесс; записи о
        // хранителе нет, как у попытки прежнего выпуска.
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(SHIM_ARG),
            "import ctypes, subprocess, sys\n\
             ctypes.CDLL(None).prctl(36, 1, 0, 0, 0)\n\
             leader = subprocess.Popen(['setsid', 'sh', '-c', 'sleep 600 & echo $!; wait'],\n\
             \x20   stdout=subprocess.PIPE, text=True)\n\
             descendant = leader.stdout.readline().strip()\n\
             leader.kill()\n\
             leader.wait()\n\
             print(leader.pid, descendant, flush=True)\n\
             sys.stdin.read()\n",
        )
        .unwrap();
        let mut lookalike = ChildGuard(
            Command::new("python3")
                .arg(SHIM_ARG)
                .arg(dir.path())
                .current_dir(dir.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut line = String::new();
        BufReader::new(lookalike.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let pids: Vec<u32> = line
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect();
        let descendant = Member {
            pid: pids[1],
            start_ticks: crate::containment::start_ticks(pids[1]).unwrap(),
        };
        let found = session_members(
            Leader {
                pid: pids[0],
                start_ticks: 1,
            },
            dir.path(),
        )
        .unwrap();
        crate::containment::signal_member(&descendant, rustix::process::Signal::KILL);
        assert!(found.members.is_empty() && found.ambiguous, "{found:?}");
    }

    #[test]
    fn session_members_of_a_failed_scan_are_unknown() {
        let session = Session::start();
        let failed: ProcessTable = || Err(io::Error::other("scan failed").into());
        assert!(
            members_in(
                session.leader(),
                Path::new("/none"),
                &HashSet::new(),
                failed
            )
            .is_err()
        );
    }
}
