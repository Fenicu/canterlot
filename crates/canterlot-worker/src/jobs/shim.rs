//! Оболочка попытки: `canterlot-worker job-shim <каталог попытки>`.
//!
//! Воркер запускает [`keep`] — хранителя дерева задачи, а тот запускает саму оболочку
//! ([`run`], тот же вызов с `--kept`). Оболочка создаёт свою сессию, поэтому не умирает
//! вместе с воркером, а вся её родня собрана в одной сессии и убирается разом. Порядок
//! важен для восстановления после сбоя:
//!
//! 1. `pid` с временем старта пишется **до** запуска команды: каталог без `pid` доказывает,
//!    что команда не запускалась;
//! 2. для аренды попытка встаёт в строгую очередь и до выдачи слота ничего не запускает;
//! 3. после аренды рабочий каталог проверяется заново и закрепляется дескриптором; под замком
//!    запуска проверяется, что воркер не передумал (отмена, брошенная попытка), и создаётся
//!    процесс команды, уже с закреплённым каталогом;
//! 4. команда идёт под `timeout`, вывод сливается в ограниченный журнал;
//! 5. `exit_code` пишется последним, через временный файл и переименование.

use std::{
    io::Read,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use rustix::process::{Pid, WaitOptions};

use super::{
    log::LogWriter,
    state::{
        self, ABANDONED, CANCEL, EXIT_CODE, LEASE_WAIT, Leader, STARTED, Spec, WORKDIR_REFUSED,
        write_atomic, write_keeper, write_leader,
    },
    workdir,
};
use crate::lease::{Kind, client};

/// Код выхода оболочки, когда аренду не дали или команду нельзя было запустить.
const LEASE_REFUSED: i32 = 75;
/// Каталог не прошёл проверку после выдачи аренды; итог определяет метка, а не этот код.
const WORKDIR_REFUSED_EXIT: i32 = 126;
const NOT_FOUND: i32 = 127;
/// Сколько после выхода команды ждём конец потока вывода: фоновый потомок мог унести
/// запись в канал и держать его открытым.
const DRAIN: Duration = Duration::from_secs(2);
/// Сколько `timeout` ждёт после TERM, прежде чем убить команду.
const KILL_AFTER: &str = "10s";

/// Хранитель дерева задачи. Держит `PR_SET_CHILD_SUBREAPER`, поэтому потомки команды остаются
/// под ним, даже уйдя в свою сессию и пережив оболочку, и `jobs.sock` по предкам видит, что они
/// из задачи ([`super::origin`]). Сессия у него своя: отмена, которая сигналит сессии задачи,
/// его не трогает. Он только забирает статусы и выходит, когда потомков не осталось; итог задачи
/// воркер читает из файлов и хранителя не ждёт.
pub fn keep(dir: PathBuf) -> ExitCode {
    // Хранитель — корень дерева задачи: подcgroup агентов и приоритет OOM ставятся до
    // оболочки и команды. Воркер пишет то же значение сразу после `spawn`; эта запись
    // закрывает окно, пока воркер до неё не дошёл.
    crate::machine::cgroup_isolation::join_agents_from_env();
    crate::containment::lower_own_oom_priority();
    let _ = rustix::process::setsid();
    // Без этого потомки могли бы выйти из дерева задачи: тогда команда не запускается.
    if let Err(error) = rustix::process::set_child_subreaper(Pid::from_raw(1)) {
        eprintln!("job keeper cannot become a subreaper: {error}");
        return ExitCode::from(2);
    }
    // Запись о хранителе раньше оболочки: без неё осиротевшие процессы задачи не опознать,
    // и команда не запускается.
    let pid = std::process::id();
    let recorded = crate::containment::start_ticks(pid)
        .map_err(|error| error.to_string())
        .and_then(|start_ticks| {
            write_keeper(&dir, Leader { pid, start_ticks }).map_err(|error| error.to_string())
        });
    if let Err(error) = recorded {
        eprintln!("job keeper cannot record itself: {error}");
        return ExitCode::from(2);
    }
    // `/proc/self/exe`, а не путь: выкладка могла уже убрать файл релиза.
    let shim = std::process::Command::new("/proc/self/exe")
        .arg(state::SHIM_ARG)
        .arg(&dir)
        .arg(state::SHIM_KEPT_ARG)
        .spawn();
    if let Err(error) = shim {
        eprintln!("job shim cannot be started: {error}");
        return ExitCode::from(2);
    }
    loop {
        match rustix::process::wait(WaitOptions::empty()) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(_) => return ExitCode::SUCCESS,
        }
    }
}

pub async fn run(dir: PathBuf) -> ExitCode {
    // Лидером сессии процесс обычно ещё не является; если уже стал, это не ошибка.
    let _ = rustix::process::setsid();
    let Some(spec) = state::read_json::<Spec>(&dir.join(state::SPEC)) else {
        return ExitCode::from(2);
    };
    let pid = std::process::id();
    let Ok(start_ticks) = crate::containment::start_ticks(pid) else {
        return ExitCode::from(2);
    };
    if write_leader(&dir, Leader { pid, start_ticks }).is_err() {
        return ExitCode::from(2);
    }
    if withdrawn(&dir, &spec) {
        return ExitCode::SUCCESS;
    }
    if !admission_permits(&dir, &spec) {
        return finish(&dir, LEASE_REFUSED);
    }
    let lease = match lease_kind(&spec.lease) {
        None => None,
        Some(kind) => {
            let _ = state::touch(&dir.join(LEASE_WAIT));
            let Some(socket) = spec.lease_socket.clone() else {
                // Без сокета очереди строгая попытка не может ждать: запуск вне аренды запрещён.
                return finish(&dir, LEASE_REFUSED);
            };
            let dir_name = Path::new(&spec.workdir)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            match client::acquire_strict(socket, kind, &spec.label, &dir_name).await {
                Ok(lease) => Some(lease),
                Err(_) => return finish(&dir, LEASE_REFUSED),
            }
        }
    };
    if withdrawn(&dir, &spec) {
        return ExitCode::SUCCESS;
    }
    // Ожидание аренды могло длиться сколько угодно: путь проверяется заново и закрепляется
    // дескриптором, который станет рабочим каталогом команды.
    let Ok(pinned) = workdir::pin(&spec.workdir, &spec.allowed_roots) else {
        let _ = state::touch(&dir.join(WORKDIR_REFUSED));
        return finish(&dir, WORKDIR_REFUSED_EXIT);
    };
    let Some(code) = execute(&dir, &spec, lease.as_ref(), &pinned).await else {
        return ExitCode::SUCCESS;
    };
    drop(lease);
    finish(&dir, code)
}

fn lease_kind(name: &str) -> Option<Kind> {
    match name {
        "build" => Some(Kind::Build),
        "gate" => Some(Kind::Gate),
        _ => None,
    }
}

/// Воркер отменил попытку или признал её брошенной: команда не запускается, `exit_code`
/// не пишется, итог ставит воркер.
fn withdrawn(dir: &Path, spec: &Spec) -> bool {
    dir.join(CANCEL).exists()
        || dir.join(ABANDONED).exists()
        || dir
            .parent()
            .is_some_and(|job| job.join(format!("cancel.{}", spec.attempt)).exists())
}

/// Оболочка не доверяет номерам из окружения: разрешение берётся из файла запрета и
/// точного описания попытки (`job_id`, `attempt`, `command_id`, `dispatch_attempt`).
fn admission_permits(dir: &Path, spec: &Spec) -> bool {
    let Some(path) = crate::admission::fence_path_from_attempt_dir(dir) else {
        return false;
    };
    let Some(attempt) = crate::admission::issued_attempt_from_spec(spec) else {
        return false;
    };
    matches!(
        crate::admission::attempt_admission_at(&path, &attempt),
        Ok(crate::admission::AttemptAdmission::Open | crate::admission::AttemptAdmission::Prior)
    )
}

fn finish(dir: &Path, code: i32) -> ExitCode {
    let _ = write_atomic(
        &dir.join(EXIT_CODE),
        format!("{code} {}\n", state::now_ms()).as_bytes(),
    );
    ExitCode::SUCCESS
}

/// Запускает команду и ждёт её; `None` — попытка отозвана перед запуском, код выхода не пишется.
async fn execute(
    dir: &Path,
    spec: &Spec,
    lease: Option<&client::StrictLease>,
    workdir: &OwnedFd,
) -> Option<i32> {
    let Ok((reader, writer)) = std::io::pipe() else {
        return Some(NOT_FOUND);
    };
    let Ok(error_writer) = writer.try_clone() else {
        return Some(NOT_FOUND);
    };
    let mut command = tokio::process::Command::new("timeout");
    command
        .arg(format!("--kill-after={KILL_AFTER}"))
        .arg(format!("{}s", spec.timeout_seconds.max(1)))
        .arg("bash")
        .arg("-lc")
        .arg(&spec.shell)
        .env_clear()
        .envs(spec.env.iter().map(|(name, value)| (name, value)))
        .stdin(std::process::Stdio::null())
        .stdout(writer)
        .stderr(error_writer);
    if let Some(lease) = lease {
        command.envs(lease.env());
    }
    // `timeout` ищется по PATH задачи, а не воркера.
    if let Some((_, path)) = spec.env.iter().find(|(name, _)| name == "PATH") {
        command.env("PATH", path);
    }
    // Последняя проверка отмены и создание процесса идут под замком запуска, как и сохранение
    // отмены воркером: сохранённая отмена либо видна здесь, либо приходит, когда процесс уже
    // создан и его группу убирает наблюдатель.
    let Ok(lock) = state::StartLock::acquire(dir) else {
        return Some(NOT_FOUND);
    };
    if withdrawn(dir, spec) {
        return None;
    }
    if !admission_permits(dir, spec) {
        return Some(LEASE_REFUSED);
    }
    // Команда наследует закреплённый каталог, а не путь: подменить его уже нечем.
    if workdir::enter(workdir).is_err() {
        return Some(NOT_FOUND);
    }
    let log = LogWriter::create(dir, spec.log_max_bytes);
    test_pause(dir).await;
    if !admission_permits(dir, spec) {
        return Some(LEASE_REFUSED);
    }
    let _ = write_atomic(&dir.join(STARTED), state::now_ms().to_string().as_bytes());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => return Some(NOT_FOUND),
    };
    drop(lock);
    // Свои копии концов канала закрываются вместе с `command`: иначе конца потока не будет.
    drop(command);
    let pump = tokio::task::spawn_blocking(move || pump(reader, log));
    let status = child.wait().await;
    let _ = tokio::time::timeout(DRAIN, pump).await;
    Some(match status {
        Ok(status) => {
            use std::os::unix::process::ExitStatusExt;
            status
                .code()
                .or_else(|| status.signal().map(|signal| 128 + signal))
                .unwrap_or(1)
        }
        Err(_) => 1,
    })
}

/// Тестовый шов: с `CANTERLOT_JOB_SHIM_PAUSE` оболочка перед созданием процесса команды
/// отмечает `pause_reached` в каталоге попытки и ждёт `pause_release`. Без переменной
/// (в работе) ничего не делает; тесты ставят её через обёртку вокруг исполняемого файла.
async fn test_pause(dir: &Path) {
    if std::env::var_os("CANTERLOT_JOB_SHIM_PAUSE").is_none() {
        return;
    }
    let _ = state::touch(&dir.join("pause_reached"));
    while !dir.join("pause_release").exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Читает общий канал stdout и stderr в журнал. Ошибка записи (диск) не останавливает
/// чтение: иначе команда зависла бы на заполненном канале.
fn pump(mut reader: std::io::PipeReader, log: std::io::Result<LogWriter>) {
    let mut log = log.ok();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                if let Some(writer) = log.as_mut()
                    && writer.write(&buffer[..read]).is_err()
                {
                    log = None;
                }
            }
        }
    }
}
