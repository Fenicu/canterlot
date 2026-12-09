//! Изоляция агентских деревьев в собственной подcgroup воркера.
//!
//! Служба получает `Delegate=yes`, и воркер заводит в своей cgroup два листа:
//! `control` — сам воркер и его служебные команды, `agents` — сопровождения, хранители
//! задач и всё, что они запускают, с пределами `memory.high` и `memory.max`. Пока
//! агентские сборки живут в одной cgroup с воркером, перегрузка машины вытесняет в своп
//! страницы самого воркера, и главный цикл перестаёт поворачиваться.
//!
//! Раскладка не обязательна: без cgroup v2, без делегирования, в контейнере и при любой
//! ошибке записи воркер пишет одну строку `cgroup_isolation_unavailable` и работает как
//! раньше. Старт из-за неё не отказывает никогда.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use super::cgroup;

/// Переменная окружения с файлом `cgroup.procs` подcgroup агентов. Её ставит воркер
/// при запуске сопровождения и хранителя задачи.
pub const AGENTS_PROCS_ENV: &str = "CANTERLOT_CGROUP_AGENTS";

/// Доля `MemTotal` по умолчанию для `memory.high`: дальше ядро сначала тормозит агентов.
pub const DEFAULT_MEMORY_HIGH_PERCENT: u8 = 75;
/// Доля `MemTotal` по умолчанию для `memory.max`: жёсткий предел агентской подcgroup.
pub const DEFAULT_MEMORY_MAX_PERCENT: u8 = 90;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Каталог cgroup юнита: в нём лежат `control` и `agents`.
    pub unit: PathBuf,
    /// Лист самого воркера.
    pub control: PathBuf,
    /// Подcgroup агентских деревьев.
    pub agents: PathBuf,
}

impl Layout {
    pub fn agents_procs(&self) -> PathBuf {
        self.agents.join("cgroup.procs")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Unavailable {
    #[error("not a cgroup v2 hierarchy")]
    NotUnified,
    #[error("the worker cgroup is not delegated to the worker")]
    NotDelegated,
    #[error("the unit cgroup has processes other than the worker")]
    NotAlone,
    #[error("the memory controller is not available to the worker cgroup")]
    NoMemoryController,
    #[error("cgroup I/O failed: {0}")]
    Io(#[from] io::Error),
}

/// `MemTotal` из `/proc/meminfo` в байтах.
pub fn mem_total_bytes(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let mut parts = line.split_whitespace();
    let size = parts.next()?.parse::<u64>().ok()?;
    (parts.next() == Some("kB")).then(|| size.saturating_mul(1024))
}

/// Пределы агентской подcgroup: доли `MemTotal`, не меньше страницы.
pub fn limits(mem_total_bytes: u64, high_percent: u8, max_percent: u8) -> (u64, u64) {
    let share = |percent: u8| {
        mem_total_bytes
            .saturating_mul(u64::from(percent))
            .saturating_div(100)
            .max(4096)
    };
    (share(high_percent), share(max_percent))
}

/// Завести раскладку, если cgroup это позволяет. Никогда не отказывает старту: при любой
/// причине пишет одну строку `cgroup_isolation_unavailable` и возвращает `None`.
pub fn start(config: &crate::config::WorkerConfig) -> Option<Layout> {
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let Some(total) = mem_total_bytes(&meminfo) else {
        tracing::warn!(
            kind = "cgroup_isolation_unavailable",
            reason = "MemTotal is unknown",
            "agent processes stay in the worker cgroup"
        );
        return None;
    };
    let (high, max) = limits(
        total,
        config.machine.agents_memory_high_percent,
        config.machine.agents_memory_max_percent,
    );
    let proc_self = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    match setup(
        &proc_self,
        Path::new("/sys/fs/cgroup"),
        std::process::id(),
        high,
        max,
    ) {
        Ok(layout) => {
            tracing::info!(
                kind = "cgroup_isolation",
                agents = %layout.agents.display(),
                memory_high_bytes = high,
                memory_max_bytes = max,
                "agent processes are isolated in their own cgroup"
            );
            let _ = AGENTS_PROCS.set(Some(layout.agents_procs()));
            Some(layout)
        }
        Err(error) => {
            tracing::warn!(
                kind = "cgroup_isolation_unavailable",
                reason = %error,
                "agent processes stay in the worker cgroup"
            );
            None
        }
    }
}

/// Завести или переиспользовать раскладку в cgroup, названной `/proc/self/cgroup`.
/// `mount_root` — корень cgroupfs (в тестах подменяется временным каталогом).
pub fn setup(
    proc_self_cgroup: &str,
    mount_root: &Path,
    pid: u32,
    memory_high_bytes: u64,
    memory_max_bytes: u64,
) -> Result<Layout, Unavailable> {
    let unit =
        cgroup::own_cgroup_path(proc_self_cgroup, mount_root).ok_or(Unavailable::NotUnified)?;
    // Делегирование: писать в оба файла вправе только владелец поддерева. Проверка
    // открытием ничего не меняет, а старый юнит без `Delegate=yes` на этом и уходит
    // в запасной путь, если файлы закрыты.
    for name in ["cgroup.procs", "cgroup.subtree_control"] {
        fs::OpenOptions::new()
            .write(true)
            .open(unit.join(name))
            .map_err(|_| Unavailable::NotDelegated)?;
    }
    let controllers = fs::read_to_string(unit.join("cgroup.controllers"))?;
    if !controllers.split_whitespace().any(|name| name == "memory") {
        return Err(Unavailable::NoMemoryController);
    }
    // Раскладка заводится, только когда в cgroup юнита остался один воркер. Иначе это
    // чужой процесс (в тестах — живой воркер машины, после обновления — сопровождения
    // прежнего выпуска), и перетаскивать его под новый предел вслепую нельзя.
    if !only_self(&fs::read_to_string(unit.join("cgroup.procs"))?, pid) {
        return Err(Unavailable::NotAlone);
    }

    let control = unit.join("control");
    let agents = unit.join("agents");
    create_dir(&control)?;
    create_dir(&agents)?;
    // cgroup v2 не даёт включить контроллеры детям, пока в самой cgroup есть процессы:
    // сначала переезжает сам воркер, и только потом включается память.
    write_value(&control.join("cgroup.procs"), pid)?;
    write_value(&unit.join("cgroup.subtree_control"), "+memory")?;
    write_value(&agents.join("memory.high"), memory_high_bytes)?;
    write_value(&agents.join("memory.max"), memory_max_bytes)?;
    Ok(Layout {
        unit,
        control,
        agents,
    })
}

/// В cgroup юнита ровно один процесс — сам воркер.
fn only_self(procs: &str, pid: u32) -> bool {
    let mut seen = false;
    for line in procs.lines() {
        let Ok(other) = line.trim().parse::<u32>() else {
            continue;
        };
        if other == pid {
            seen = true;
        } else {
            return false;
        }
    }
    seen
}

fn create_dir(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::metadata(path)?.is_dir() {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} is not a directory", path.display()),
                ))
            }
        }
        Err(error) => Err(error),
    }
}

fn write_value(path: &Path, value: impl std::fmt::Display) -> io::Result<()> {
    fs::write(path, value.to_string())
}

/// Войти в подcgroup агентов до первого ребёнка. Переменную ставит воркер; без неё
/// (старый воркер, тесты, ручной запуск) это no-op.
///
/// Пишет сам процесс, а не воркер после `spawn`: между возвратом `spawn` и записью
/// воркера сопровождение успело бы запустить CLI, и тот остался бы в cgroup воркера.
pub fn join_agents_from_env() {
    let Some(path) = std::env::var_os(AGENTS_PROCS_ENV).map(PathBuf::from) else {
        return;
    };
    if let Err(error) = write_value(&path, std::process::id()) {
        tracing::debug!(reason = %error, "agent process stays in the worker cgroup");
    }
}

/// Файл `cgroup.procs` подcgroup агентов: его передают места запуска. `None`, пока
/// раскладка не заведена.
pub fn agents_procs() -> Option<&'static Path> {
    AGENTS_PROCS.get().and_then(Option::as_deref)
}

static AGENTS_PROCS: OnceLock<Option<PathBuf>> = OnceLock::new();

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_unit(root: &Path, procs: &str) -> PathBuf {
        let unit = root.join("user.slice/canterlot-worker.service");
        fs::create_dir_all(&unit).unwrap();
        fs::write(unit.join("cgroup.procs"), procs).unwrap();
        fs::write(unit.join("cgroup.subtree_control"), "").unwrap();
        fs::write(unit.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(unit.join("memory.current"), "0\n").unwrap();
        unit
    }

    fn self_cgroup(unit: &Path, root: &Path) -> String {
        format!(
            "1:name=systemd:/ignored\n0::/{}\n",
            unit.strip_prefix(root).unwrap().display()
        )
    }

    #[test]
    fn setup_builds_the_layout_and_writes_the_limits() {
        let root = tempfile::tempdir().unwrap();
        let unit = fake_unit(root.path(), "4242\n");
        let layout = setup(
            &self_cgroup(&unit, root.path()),
            root.path(),
            4242,
            7_500,
            9_000,
        )
        .expect("delegated cgroup");
        assert_eq!(layout.unit, unit);
        assert_eq!(
            fs::read_to_string(layout.control.join("cgroup.procs"))
                .unwrap()
                .trim(),
            "4242"
        );
        assert_eq!(
            fs::read_to_string(unit.join("cgroup.subtree_control"))
                .unwrap()
                .trim(),
            "+memory"
        );
        assert_eq!(
            fs::read_to_string(layout.agents.join("memory.high"))
                .unwrap()
                .trim(),
            "7500"
        );
        assert_eq!(
            fs::read_to_string(layout.agents.join("memory.max"))
                .unwrap()
                .trim(),
            "9000"
        );
        assert_eq!(
            layout.agents_procs(),
            layout.agents.join("cgroup.procs"),
            "spawn sites join through this file"
        );
    }

    #[test]
    fn setup_reuses_an_existing_layout_and_keeps_its_members() {
        let root = tempfile::tempdir().unwrap();
        let unit = fake_unit(root.path(), "4242\n");
        fs::create_dir(unit.join("control")).unwrap();
        fs::create_dir(unit.join("agents")).unwrap();
        fs::write(unit.join("agents/cgroup.procs"), "777\n").unwrap();
        let layout =
            setup(&self_cgroup(&unit, root.path()), root.path(), 4242, 1, 2).expect("reuse");
        assert_eq!(
            fs::read_to_string(layout.agents.join("cgroup.procs")).unwrap(),
            "777\n",
            "a supervisor from the previous worker stays in agents"
        );
    }

    #[test]
    fn setup_refuses_a_cgroup_shared_with_other_processes() {
        let root = tempfile::tempdir().unwrap();
        let unit = fake_unit(root.path(), "4242\n999\n");
        let error = setup(&self_cgroup(&unit, root.path()), root.path(), 4242, 1, 2).unwrap_err();
        assert!(matches!(error, Unavailable::NotAlone), "{error}");
        assert!(
            !unit.join("control").exists(),
            "nothing is created before the decision"
        );
    }

    #[test]
    fn setup_refuses_a_cgroup_v1_process() {
        let root = tempfile::tempdir().unwrap();
        let unit = fake_unit(root.path(), "4242\n");
        let error = setup(
            &format!("1:name=systemd:{}\n", unit.display()),
            root.path(),
            4242,
            1,
            2,
        )
        .unwrap_err();
        assert!(matches!(error, Unavailable::NotUnified), "{error}");
    }

    #[test]
    fn setup_refuses_a_cgroup_without_the_memory_controller() {
        let root = tempfile::tempdir().unwrap();
        let unit = fake_unit(root.path(), "4242\n");
        fs::write(unit.join("cgroup.controllers"), "cpu pids\n").unwrap();
        let error = setup(&self_cgroup(&unit, root.path()), root.path(), 4242, 1, 2).unwrap_err();
        assert!(matches!(error, Unavailable::NoMemoryController), "{error}");
        assert!(!unit.join("control").exists());
    }

    #[test]
    fn setup_refuses_a_cgroup_it_cannot_write() {
        let root = tempfile::tempdir().unwrap();
        let unit = fake_unit(root.path(), "4242\n");
        // Нет файла, в который вправе писать только владелец поддерева.
        fs::remove_file(unit.join("cgroup.subtree_control")).unwrap();
        let error = setup(&self_cgroup(&unit, root.path()), root.path(), 4242, 1, 2).unwrap_err();
        assert!(matches!(error, Unavailable::NotDelegated), "{error}");
        assert!(!unit.join("control").exists());
    }

    #[test]
    fn limits_are_percentages_of_mem_total_with_a_page_floor() {
        assert_eq!(
            limits(32 * 1024 * 1024 * 1024, 75, 90),
            (25_769_803_776, 30_923_764_531)
        );
        assert_eq!(limits(0, 75, 90), (4096, 4096));
    }

    #[test]
    fn mem_total_is_read_from_meminfo() {
        assert_eq!(
            mem_total_bytes("MemTotal:       32768000 kB\nMemFree:  1 kB\n"),
            Some(33_554_432_000)
        );
        assert_eq!(mem_total_bytes("MemFree: 1 kB\n"), None);
        assert_eq!(mem_total_bytes("MemTotal: 100\n"), None);
    }

    #[test]
    fn only_self_accepts_the_worker_alone() {
        assert!(only_self("4242\n", 4242));
        assert!(!only_self("", 4242), "an empty cgroup is not the worker");
        assert!(!only_self("4242\n7\n", 4242));
        assert!(!only_self("7\n", 4242));
    }

    /// Настоящая cgroup: тест перезапускает себя в отдельном делегированном scope через
    /// `systemd-run --user` и проверяет раскладку. По умолчанию не идёт: нужен живой
    /// пользовательский systemd и `XDG_RUNTIME_DIR`; чужую службу тест не трогает,
    /// временный scope исчезает вместе с процессом.
    #[test]
    #[ignore = "needs a live user systemd (systemd-run --user)"]
    fn real_delegated_scope_gets_the_layout() {
        const CHILD: &str = "CANTERLOT_CGROUP_REAL_CHILD";
        const TEST: &str = "machine::cgroup_isolation::tests::real_delegated_scope_gets_the_layout";
        if std::env::var_os(CHILD).is_some() {
            let proc_self = fs::read_to_string("/proc/self/cgroup").unwrap();
            let layout = setup(
                &proc_self,
                Path::new("/sys/fs/cgroup"),
                std::process::id(),
                64 << 20,
                128 << 20,
            )
            .expect("a delegated scope");
            assert!(layout.control.is_dir());
            assert!(layout.agents.is_dir());
            assert_eq!(
                fs::read_to_string(layout.agents.join("memory.max"))
                    .unwrap()
                    .trim(),
                (128 << 20).to_string()
            );
            return;
        }
        let name = format!("canterlot-cgroup-test-{}", std::process::id());
        let status = std::process::Command::new("systemd-run")
            .args([
                "--user",
                "--scope",
                "--unit",
                &name,
                "-p",
                "Delegate=yes",
                "--",
            ])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--ignored", "--nocapture"])
            .env(CHILD, "1")
            .status()
            .expect("systemd-run");
        assert!(status.success(), "the delegated scope run failed");
    }
}
