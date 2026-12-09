//! Изоляция агентских деревьев в подcgroup `agents` делегированного юнита.
//!
//! С `Delegate=memory pids` и `DelegateSubgroup=control` systemd сам запускает главный
//! процесс в `<unit>/control` и отдаёт воркеру остальное поддерево. Воркер заводит рядом
//! `agents` — сопровождения, хранители задач и всё, что они запускают, с пределами
//! `memory.high` и `memory.max`. Пока агентские сборки живут в одной cgroup с воркером,
//! перегрузка машины вытесняет в своп страницы самого воркера, и главный цикл перестаёт
//! поворачиваться.
//!
//! Изоляция включается только там: воркер, запущенный прямо в cgroup службы, в scope,
//! в контейнере или на cgroup v1, не трогает ни одного файла cgroupfs. Свой pid он не
//! перевозит никогда — systemd позаботился об этом сам, — и контроллеры в собственном
//! `control` не включает: иначе новый главный процесс службы некуда будет посадить и
//! перезапуск упадёт с `EBUSY`. Старт из-за изоляции не отказывает никогда.

use std::{
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use super::cgroup;

/// Переменная окружения с файлом `cgroup.procs` подcgroup агентов. Её ставит воркер
/// при запуске сопровождения и хранителя задачи.
pub const AGENTS_PROCS_ENV: &str = "CANTERLOT_CGROUP_AGENTS";

/// Лист, в который systemd кладёт главный процесс при `DelegateSubgroup=control`.
pub const CONTROL_SUBGROUP: &str = "control";
/// Подcgroup агентских деревьев рядом с `control`.
pub const AGENTS_SUBGROUP: &str = "agents";

/// Доля `MemTotal` по умолчанию для `memory.high`: дальше ядро сначала тормозит агентов.
pub const DEFAULT_MEMORY_HIGH_PERCENT: u8 = 75;
/// Доля `MemTotal` по умолчанию для `memory.max`: жёсткий предел агентской подcgroup.
pub const DEFAULT_MEMORY_MAX_PERCENT: u8 = 90;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Корень раскладки — cgroup юнита; в нём лежат `control` и `agents`.
    pub root: PathBuf,
    /// Лист самого воркера: его выбрал systemd, воркер сюда не переезжает.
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
    #[error("the worker was not started in the control sub-cgroup of a service unit")]
    NotInControl,
    #[error("the unit cgroup still has processes")]
    RootNotEmpty,
    #[error("the memory controller is not available to the unit cgroup")]
    NoMemoryController,
    #[error("cgroup I/O failed: {0}")]
    Io(#[from] io::Error),
}

/// Часть cgroupfs, нужная раскладке. Тесты подменяют её каталогом, который отказывает в
/// записях так же, как ядро: процесс нельзя поселить в cgroup с включёнными для детей
/// контроллерами, а контроллеры нельзя включить в cgroup, где уже есть процессы.
pub trait CgroupFs {
    fn read(&self, path: &Path) -> io::Result<String>;
    fn write(&self, path: &Path, value: &str) -> io::Result<()>;
    fn create_dir(&self, path: &Path) -> io::Result<()>;
    fn is_dir(&self, path: &Path) -> bool;
}

/// Настоящая cgroupfs.
pub struct RealCgroupFs;

impl CgroupFs for RealCgroupFs {
    fn read(&self, path: &Path) -> io::Result<String> {
        fs::read_to_string(path)
    }

    fn write(&self, path: &Path, value: &str) -> io::Result<()> {
        fs::write(path, value)
    }

    fn create_dir(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn is_dir(&self, path: &Path) -> bool {
        path.is_dir()
    }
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
        &RealCgroupFs,
        &proc_self,
        Path::new("/sys/fs/cgroup"),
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

/// Завести или переиспользовать раскладку по строке `/proc/self/cgroup`.
///
/// Единственное доказательство делегирования — сам факт запуска внутри `<unit>/control`:
/// не делегированный юнит не кладёт туда главный процесс. Права записи на `cgroup.procs`
/// и `cgroup.subtree_control` ничего не доказывают: в пользовательском юните эти файлы и
/// так принадлежат пользователю.
pub fn setup(
    fs: &dyn CgroupFs,
    proc_self_cgroup: &str,
    mount_root: &Path,
    memory_high_bytes: u64,
    memory_max_bytes: u64,
) -> Result<Layout, Unavailable> {
    let control =
        cgroup::own_cgroup_path(proc_self_cgroup, mount_root).ok_or(Unavailable::NotUnified)?;
    if control.file_name() != Some(OsStr::new(CONTROL_SUBGROUP)) {
        return Err(Unavailable::NotInControl);
    }
    // Корень раскладки — родитель `control`. Служба, а не scope: у scope главный процесс
    // тоже мог бы оказаться в `control`, но тогда раскладка принадлежит чужому юниту.
    let root = control
        .parent()
        .filter(|parent| is_service_unit(parent))
        .ok_or(Unavailable::NotInControl)?
        .to_path_buf();
    let controllers = fs.read(&root.join("cgroup.controllers"))?;
    if !has_controller(&controllers, "memory") {
        return Err(Unavailable::NoMemoryController);
    }
    // Включить контроллеры детям можно, только пока в корне нет процессов. После
    // обновления здесь могут жить сопровождения прежнего выпуска: ждём, пока они выйдут.
    if !fs.read(&root.join("cgroup.procs"))?.trim().is_empty() {
        return Err(Unavailable::RootNotEmpty);
    }

    let agents = root.join(AGENTS_SUBGROUP);
    ensure_dir(fs, &agents)?;
    // `pids` не задаёт пределов, но без него агентская сборка может занять все pid машины.
    let enabled = fs.read(&root.join("cgroup.subtree_control"))?;
    let missing: String = ["memory", "pids"]
        .into_iter()
        .filter(|name| has_controller(&controllers, name) && !has_controller(&enabled, name))
        .map(|name| format!("+{name} "))
        .collect();
    if !missing.is_empty() {
        fs.write(&root.join("cgroup.subtree_control"), missing.trim_end())?;
    }
    set_limit(fs, &agents.join("memory.high"), memory_high_bytes)?;
    set_limit(fs, &agents.join("memory.max"), memory_max_bytes)?;
    Ok(Layout {
        root,
        control,
        agents,
    })
}

/// Воркер запущен внутри `<unit>/control` службы.
fn is_service_unit(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.len() > ".service".len() && name.ends_with(".service"))
}

fn has_controller(list: &str, name: &str) -> bool {
    list.split_whitespace().any(|entry| entry == name)
}

/// Поставить предел, только если он отличается от уже записанного. Повторная запись того
/// же `memory.high` при использовании выше него заставляет ядро синхронно вытеснять
/// агентские страницы — на перегруженной машине это задерживает старт и может уронить
/// воркер в OOM. Ядро хранит пределы страницами и округляет записанные байты вниз
/// (`page_counter_memparse`), поэтому обе стороны сравниваются в целых страницах.
fn set_limit(fs: &dyn CgroupFs, path: &Path, wanted: u64) -> io::Result<()> {
    let page = rustix::param::page_size() as u64;
    let current = fs.read(path).ok();
    let matches = current.is_some_and(|current| {
        current
            .trim()
            .parse::<u64>()
            .is_ok_and(|current| current / page == wanted / page)
    });
    if matches {
        return Ok(());
    }
    fs.write(path, &wanted.to_string())
}

fn ensure_dir(fs: &dyn CgroupFs, path: &Path) -> io::Result<()> {
    match fs.create_dir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && fs.is_dir(path) => Ok(()),
        Err(error) => Err(error),
    }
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
    if let Err(error) = join_agents(&path) {
        tracing::debug!(
            reason = %error,
            path = %path.display(),
            "agent process stays in the worker cgroup"
        );
    }
}

/// Записать свой pid в `agents/cgroup.procs`. Путь пришёл из окружения, поэтому он
/// сверяется с собственной cgroup процесса: это должен быть ровно `agents/cgroup.procs`
/// рядом с тем `control`, в котором процесс живёт. Чужой каталог с теми же именами файлов
/// так не пройдёт, даже если в нём есть `control` и `cgroup.controllers`. Файл
/// открывается без создания и обрезки: чужой путь не должен ни появиться, ни опустеть.
fn join_agents(path: &Path) -> io::Result<()> {
    let proc_self = fs::read_to_string("/proc/self/cgroup")?;
    join_agents_at(&proc_self, Path::new("/sys/fs/cgroup"), path)
}

fn join_agents_at(proc_self_cgroup: &str, mount_root: &Path, path: &Path) -> io::Result<()> {
    let control = cgroup::own_cgroup_path(proc_self_cgroup, mount_root)
        .ok_or_else(|| invalid("not a cgroup v2 process"))?;
    if control.file_name() != Some(OsStr::new(CONTROL_SUBGROUP)) {
        return Err(invalid("the process is not in a control sub-cgroup"));
    }
    let permitted = control
        .parent()
        .ok_or_else(|| invalid("the control sub-cgroup has no layout root"))?
        .join(AGENTS_SUBGROUP)
        .join("cgroup.procs");
    if path != permitted {
        return Err(invalid(
            "the procs file is not the agents cgroup of this layout",
        ));
    }
    use std::io::Write;
    fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .write_all(std::process::id().to_string().as_bytes())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.to_owned())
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
    use std::{
        os::unix::{net::UnixListener, net::UnixStream},
        sync::{Arc, Mutex},
        time::Duration,
    };

    /// Настоящий каталог с правилами ядра на записях: так старый `EBUSY` на включении
    /// контроллеров при живом процессе в cgroup проваливает тест, а не проходит молча.
    struct TestFs {
        writes: Mutex<Vec<PathBuf>>,
    }

    impl TestFs {
        fn new() -> Self {
            Self {
                writes: Mutex::new(Vec::new()),
            }
        }

        fn writes(&self) -> Vec<PathBuf> {
            self.writes.lock().unwrap().clone()
        }

        fn wrote(&self, path: &Path) -> bool {
            self.writes().iter().any(|written| written == path)
        }
    }

    fn busy(message: &str) -> io::Error {
        io::Error::new(io::ErrorKind::ResourceBusy, message.to_owned())
    }

    impl CgroupFs for TestFs {
        fn read(&self, path: &Path) -> io::Result<String> {
            fs::read_to_string(path)
        }

        fn write(&self, path: &Path, value: &str) -> io::Result<()> {
            let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
            let directory = path.parent().expect("cgroup file has a directory");
            if name == "cgroup.procs" {
                // Правило «нет внутренних процессов»: в cgroup с включёнными для детей
                // контроллерами процесса быть не может.
                let subtree = fs::read_to_string(directory.join("cgroup.subtree_control"))
                    .unwrap_or_default();
                if !subtree.trim().is_empty() {
                    return Err(busy("cgroup has controllers enabled for children"));
                }
            }
            if name == "cgroup.subtree_control" {
                let procs = fs::read_to_string(directory.join("cgroup.procs")).unwrap_or_default();
                if !procs.trim().is_empty() {
                    return Err(busy("cgroup has processes"));
                }
            }
            // Ядро хранит пределы страницами и округляет байты вниз; `max` остаётся как есть.
            let rounded = matches!(name, "memory.high" | "memory.max")
                .then(|| value.trim().parse::<u64>().ok())
                .flatten()
                .map(|bytes| {
                    let page = rustix::param::page_size() as u64;
                    (bytes / page * page).to_string()
                });
            self.writes.lock().unwrap().push(path.to_path_buf());
            fs::write(path, rounded.as_deref().unwrap_or(value))
        }

        fn create_dir(&self, path: &Path) -> io::Result<()> {
            fs::create_dir(path)
        }

        fn is_dir(&self, path: &Path) -> bool {
            path.is_dir()
        }
    }

    /// Корень раскладки: cgroup юнита с пустым `cgroup.procs`; главный процесс systemd
    /// держит в `control`.
    fn fake_unit(root: &Path, pid: u32) -> PathBuf {
        let unit = root.join(
            "user.slice/user-1000.slice/user@1000.service/app.slice/canterlot-worker.service",
        );
        fs::create_dir_all(unit.join(CONTROL_SUBGROUP)).unwrap();
        fs::write(unit.join("cgroup.procs"), "").unwrap();
        fs::write(unit.join("cgroup.subtree_control"), "").unwrap();
        fs::write(unit.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        fs::write(unit.join("memory.current"), "0\n").unwrap();
        fs::write(
            unit.join(CONTROL_SUBGROUP).join("cgroup.procs"),
            format!("{pid}\n"),
        )
        .unwrap();
        unit
    }

    fn self_cgroup(unit: &Path, root: &Path) -> String {
        format!(
            "1:name=systemd:/ignored\n0::/{}\n",
            unit.strip_prefix(root).unwrap().display()
        )
    }

    fn control_self(unit: &Path, root: &Path) -> String {
        self_cgroup(&unit.join(CONTROL_SUBGROUP), root)
    }

    #[test]
    fn setup_isolates_in_the_control_leaf_and_never_moves_itself() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let unit = fake_unit(root, 4242);
        let fs = TestFs::new();
        let layout =
            setup(&fs, &control_self(&unit, root), root, 8_192, 12_288).expect("a delegated unit");
        assert_eq!(layout.root, unit);
        assert_eq!(layout.control, unit.join(CONTROL_SUBGROUP));
        assert_eq!(
            fs::read_to_string(unit.join(CONTROL_SUBGROUP).join("cgroup.procs"))
                .unwrap()
                .trim(),
            "4242",
            "the worker left its pid where systemd put it"
        );
        assert!(
            !fs.wrote(&unit.join(CONTROL_SUBGROUP).join("cgroup.procs")),
            "the worker must not write its own cgroup.procs"
        );
        assert!(
            !fs.wrote(&unit.join(CONTROL_SUBGROUP).join("cgroup.subtree_control")),
            "the worker must not enable controllers in its own leaf"
        );
        assert_eq!(
            fs::read_to_string(unit.join("cgroup.subtree_control"))
                .unwrap()
                .trim(),
            "+memory +pids"
        );
        assert_eq!(
            fs::read_to_string(layout.agents.join("memory.high"))
                .unwrap()
                .trim(),
            "8192"
        );
        assert_eq!(
            fs::read_to_string(layout.agents.join("memory.max"))
                .unwrap()
                .trim(),
            "12288"
        );
        assert_eq!(
            layout.agents_procs(),
            layout.agents.join("cgroup.procs"),
            "spawn sites join through this file"
        );
    }

    #[test]
    fn setup_refuses_the_unit_cgroup_itself_and_writes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let unit = fake_unit(root, 4242);
        let fs = TestFs::new();
        let error = setup(&fs, &self_cgroup(&unit, root), root, 1, 2).unwrap_err();
        assert!(matches!(error, Unavailable::NotInControl), "{error}");
        assert!(
            fs.writes().is_empty(),
            "a unit without DelegateSubgroup gets no writes at all: {:?}",
            fs.writes()
        );
        assert!(!unit.join(AGENTS_SUBGROUP).exists());
    }

    #[test]
    fn setup_reuses_agents_with_members_and_keeps_the_worker_in_place() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let unit = fake_unit(root, 4242);
        fs::create_dir(unit.join(AGENTS_SUBGROUP)).unwrap();
        fs::write(unit.join(AGENTS_SUBGROUP).join("cgroup.procs"), "777\n").unwrap();
        fs::write(unit.join("cgroup.subtree_control"), "memory pids\n").unwrap();
        let fs = TestFs::new();
        let layout = setup(&fs, &control_self(&unit, root), root, 1, 2).expect("reuse");
        assert_eq!(
            fs::read_to_string(layout.agents.join("cgroup.procs")).unwrap(),
            "777\n",
            "a supervisor from the previous worker stays in agents"
        );
        assert!(
            !fs.wrote(&unit.join("cgroup.subtree_control")),
            "already enabled controllers are not written again"
        );
        assert!(!fs.wrote(&unit.join(CONTROL_SUBGROUP).join("cgroup.procs")));
    }

    /// Раскладка с готовыми пределами: перезапуск не должен переписывать то же значение.
    fn layout_with_limits(root: &Path, high: &str, max: &str) -> PathBuf {
        let unit = fake_unit(root, 4242);
        fs::create_dir(unit.join(AGENTS_SUBGROUP)).unwrap();
        fs::write(unit.join(AGENTS_SUBGROUP).join("cgroup.procs"), "").unwrap();
        fs::write(unit.join("cgroup.subtree_control"), "memory pids\n").unwrap();
        fs::write(unit.join(AGENTS_SUBGROUP).join("memory.high"), high).unwrap();
        fs::write(unit.join(AGENTS_SUBGROUP).join("memory.max"), max).unwrap();
        unit
    }

    #[test]
    fn setup_skips_memory_limits_that_already_match() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let unit = layout_with_limits(root, "8192\n", "12288\n");
        let fs = TestFs::new();
        setup(&fs, &control_self(&unit, root), root, 8_192, 12_288).expect("reuse");
        assert!(
            !fs.wrote(&unit.join(AGENTS_SUBGROUP).join("memory.high")),
            "an unchanged memory.high is not rewritten: {:?}",
            fs.writes()
        );
        assert!(
            !fs.wrote(&unit.join(AGENTS_SUBGROUP).join("memory.max")),
            "an unchanged memory.max is not rewritten"
        );
    }

    #[test]
    fn setup_rewrites_only_the_memory_limit_that_differs() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let unit = layout_with_limits(root, "8192\n", "12288\n");
        let fs = TestFs::new();
        setup(&fs, &control_self(&unit, root), root, 16_384, 12_288).expect("reuse");
        assert!(
            fs.wrote(&unit.join(AGENTS_SUBGROUP).join("memory.high")),
            "a new memory.high is written"
        );
        assert_eq!(
            fs::read_to_string(unit.join(AGENTS_SUBGROUP).join("memory.high")).unwrap(),
            "16384"
        );
        assert!(
            !fs.wrote(&unit.join(AGENTS_SUBGROUP).join("memory.max")),
            "the equal memory.max is left alone"
        );
    }

    #[test]
    fn setup_does_not_rewrite_a_limit_the_kernel_rounded_down() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let unit = fake_unit(root, 4242);
        fs::create_dir(unit.join(AGENTS_SUBGROUP)).unwrap();
        fs::write(unit.join("cgroup.subtree_control"), "memory pids\n").unwrap();
        // Пределы из `limits()` — доля `MemTotal`, а не страницы: ядро округлит их вниз.
        let total = mem_total_bytes("MemTotal:       16382952 kB\n").unwrap();
        let (high, max) = limits(total, 75, 90);
        assert_ne!(high % 4096, 0, "the wanted share is not page-aligned");
        assert_ne!(max % 4096, 0, "the wanted share is not page-aligned");
        let first = TestFs::new();
        setup(&first, &control_self(&unit, root), root, high, max).expect("the first start");
        assert!(
            first.wrote(&unit.join(AGENTS_SUBGROUP).join("memory.high")),
            "the first start writes the limit"
        );
        assert!(first.wrote(&unit.join(AGENTS_SUBGROUP).join("memory.max")));
        // Ядро прочитает записанное как число страниц: второй старт видит те же пределы.
        let second = TestFs::new();
        setup(&second, &control_self(&unit, root), root, high, max).expect("the second start");
        assert!(
            !second.wrote(&unit.join(AGENTS_SUBGROUP).join("memory.high")),
            "a limit the kernel rounded down is not rewritten: {:?}",
            second.writes()
        );
        assert!(
            !second.wrote(&unit.join(AGENTS_SUBGROUP).join("memory.max")),
            "a limit the kernel rounded down is not rewritten: {:?}",
            second.writes()
        );
    }

    #[test]
    fn setup_refuses_a_non_control_leaf() {
        for leaf in [AGENTS_SUBGROUP, "other"] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let unit = fake_unit(root, 4242);
            fs::create_dir(unit.join(leaf)).unwrap();
            fs::write(unit.join(leaf).join("cgroup.procs"), "4242\n").unwrap();
            let fs = TestFs::new();
            let error = setup(&fs, &self_cgroup(&unit.join(leaf), root), root, 1, 2).unwrap_err();
            assert!(
                matches!(error, Unavailable::NotInControl),
                "{leaf}: {error}"
            );
            assert!(fs.writes().is_empty());
        }
    }

    #[test]
    fn setup_refuses_a_scope_even_inside_control() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let scope = root
            .join("user.slice/user-1000.slice/user@1000.service/app.slice/canterlot-test.scope");
        fs::create_dir_all(scope.join(CONTROL_SUBGROUP)).unwrap();
        fs::write(scope.join("cgroup.procs"), "").unwrap();
        fs::write(scope.join("cgroup.controllers"), "memory pids\n").unwrap();
        fs::write(scope.join("cgroup.subtree_control"), "").unwrap();
        let fs = TestFs::new();
        let error = setup(&fs, &control_self(&scope, root), root, 1, 2).unwrap_err();
        assert!(matches!(error, Unavailable::NotInControl), "{error}");
        assert!(fs.writes().is_empty());
    }

    #[test]
    fn setup_refuses_a_cgroup_v1_process() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let unit = fake_unit(root, 4242);
        let fs = TestFs::new();
        let error = setup(
            &fs,
            &format!("1:name=systemd:{}\n", unit.display()),
            root,
            1,
            2,
        )
        .unwrap_err();
        assert!(matches!(error, Unavailable::NotUnified), "{error}");
    }

    #[test]
    fn setup_refuses_a_cgroup_without_the_memory_controller() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let unit = fake_unit(root, 4242);
        fs::write(unit.join("cgroup.controllers"), "cpu pids\n").unwrap();
        let fs = TestFs::new();
        let error = setup(&fs, &control_self(&unit, root), root, 1, 2).unwrap_err();
        assert!(matches!(error, Unavailable::NoMemoryController), "{error}");
        assert!(!unit.join(AGENTS_SUBGROUP).exists());
    }

    #[test]
    fn setup_refuses_a_unit_cgroup_that_still_has_processes() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let unit = fake_unit(root, 4242);
        // Сопровождения прежнего выпуска остались в корне cgroup юнита.
        fs::write(unit.join("cgroup.procs"), "777\n").unwrap();
        let fs = TestFs::new();
        let error = setup(&fs, &control_self(&unit, root), root, 1, 2).unwrap_err();
        assert!(matches!(error, Unavailable::RootNotEmpty), "{error}");
        assert!(fs.writes().is_empty());
    }

    #[test]
    fn the_fake_filesystem_refuses_the_kernel_rules() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let unit = fake_unit(root, 4242);
        let fs = TestFs::new();
        fs::write(unit.join("cgroup.procs"), "777\n").unwrap();
        assert_eq!(
            fs.write(&unit.join("cgroup.subtree_control"), "+memory")
                .unwrap_err()
                .kind(),
            io::ErrorKind::ResourceBusy,
            "controllers cannot be enabled while the cgroup has processes"
        );
        fs::write(unit.join("cgroup.procs"), "").unwrap();
        fs::write(
            unit.join(CONTROL_SUBGROUP).join("cgroup.subtree_control"),
            "memory",
        )
        .unwrap();
        assert_eq!(
            fs.write(&unit.join(CONTROL_SUBGROUP).join("cgroup.procs"), "4242")
                .unwrap_err()
                .kind(),
            io::ErrorKind::ResourceBusy,
            "a process cannot move into a cgroup with controllers enabled for children"
        );
    }

    #[test]
    fn join_agents_writes_only_into_the_layout_root() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let unit = fake_unit(root, 4242);
        fs::create_dir(unit.join(AGENTS_SUBGROUP)).unwrap();
        fs::write(unit.join(AGENTS_SUBGROUP).join("cgroup.procs"), "").unwrap();
        let path = unit.join(AGENTS_SUBGROUP).join("cgroup.procs");
        join_agents_at(&control_self(&unit, root), root, &path).expect("a real layout procs file");
        assert_eq!(
            fs::read_to_string(&path).unwrap().trim(),
            std::process::id().to_string()
        );
    }

    #[test]
    fn join_agents_refuses_a_foreign_path_without_creating_it() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let unit = fake_unit(root, 4242);
        let proc_self = control_self(&unit, root);
        let foreign = root.join("agents/cgroup.procs");
        assert!(join_agents_at(&proc_self, root, &foreign).is_err());
        assert!(!foreign.exists(), "the file is not created");
        fs::create_dir_all(root.join("agents")).unwrap();
        fs::write(&foreign, "1\n").unwrap();
        assert!(join_agents_at(&proc_self, root, &foreign).is_err());
        assert_eq!(
            fs::read_to_string(&foreign).unwrap(),
            "1\n",
            "the file is not truncated"
        );
        assert!(join_agents_at(&proc_self, root, &root.join("cgroup.procs")).is_err());
        assert!(join_agents_at(&proc_self, root, &root.join("agents/other")).is_err());
    }

    #[test]
    fn join_agents_refuses_a_decoy_layout_with_the_same_file_names() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let unit = fake_unit(root, 4242);
        // Чужой каталог повторяет имена: `control`, `cgroup.controllers`, `agents`.
        let decoy = root.join("decoy");
        fs::create_dir_all(decoy.join(AGENTS_SUBGROUP)).unwrap();
        fs::create_dir(decoy.join(CONTROL_SUBGROUP)).unwrap();
        fs::write(decoy.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
        let decoy_procs = decoy.join(AGENTS_SUBGROUP).join("cgroup.procs");
        fs::write(&decoy_procs, "").unwrap();
        let error = join_agents_at(&control_self(&unit, root), root, &decoy_procs).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        assert_eq!(
            fs::read_to_string(&decoy_procs).unwrap(),
            "",
            "the decoy file is not touched"
        );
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

    /// Настоящая cgroup: тест запускает себя временной пользовательской службой с
    /// `DelegateSubgroup=control`, заводит раскладку, оставляет живого ребёнка в `agents`
    /// и перезапускает службу. Это ровно тот перезапуск, который падал с `EBUSY`, когда
    /// воркер включал контроллеры в собственной cgroup.
    ///
    /// По умолчанию не идёт: нужен живой пользовательский systemd 254 или новее.
    /// Чужую службу тест не трогает: имя содержит pid, юнит временный и снимается в конце.
    #[test]
    #[ignore = "needs a live user systemd with systemd 254 or newer (systemd-run --user)"]
    fn real_service_restart_keeps_the_layout() {
        const CHILD: &str = "CANTERLOT_CGROUP_REAL_CHILD";
        const STATE: &str = "CANTERLOT_CGROUP_REAL_STATE";
        const SOCKET: &str = "CANTERLOT_CGROUP_REAL_SOCKET";
        const TEST: &str =
            "machine::cgroup_isolation::tests::real_service_restart_keeps_the_layout";
        if std::env::var_os(CHILD).is_some() {
            child_of_real_service(&real_state(), &real_socket());
            return;
        }

        let state = tempfile::Builder::new()
            .prefix("cg561")
            .tempdir_in("/tmp")
            .expect("state directory");
        let socket_path = state.path().join("ready.sock");
        let listener = Arc::new(UnixListener::bind(&socket_path).expect("ready socket"));
        let name = format!("canterlot-test-561-{}", std::process::id());
        let unit = format!("{name}.service");
        let mut cleanup = Cleanup {
            name: name.clone(),
            unit: unit.clone(),
            supervisor: None,
        };

        let started = systemd_command(
            "systemd-run",
            &[
                "--user".to_owned(),
                format!("--unit={name}"),
                "--property=Type=exec".to_owned(),
                "--property=Delegate=memory pids".to_owned(),
                "--property=DelegateSubgroup=control".to_owned(),
                "--property=KillMode=process".to_owned(),
                "--property=OOMPolicy=continue".to_owned(),
                format!("--setenv={CHILD}=1"),
                format!("--setenv={STATE}={}", state.path().display()),
                format!("--setenv={SOCKET}={}", socket_path.display()),
                "--".to_owned(),
                std::env::current_exe()
                    .expect("test binary")
                    .display()
                    .to_string(),
                "--exact".to_owned(),
                TEST.to_owned(),
                "--ignored".to_owned(),
                "--nocapture".to_owned(),
            ],
        );
        assert!(started, "systemd-run --user start failed");

        let first = Ready::parse(&listen_for_ready(&listener));
        cleanup.supervisor = Some(first.supervisor);
        assert!(
            Path::new(&format!("/proc/{}", first.supervisor)).exists(),
            "the supervisor is alive after start"
        );

        assert!(
            user_systemctl(&["restart", &unit]),
            "restart with a live supervisor in agents failed"
        );
        let second = Ready::parse(&listen_for_ready(&listener));
        assert_ne!(
            first.main, second.main,
            "systemd started a new main process"
        );
        assert_eq!(
            first.supervisor, second.supervisor,
            "the supervisor in agents survived the restart"
        );

        let agents = PathBuf::from(&second.agents);
        assert_eq!(
            fs::read_to_string(agents.join("cgroup.procs"))
                .unwrap()
                .trim(),
            second.supervisor.to_string()
        );
        assert_eq!(
            fs::read_to_string(agents.join("memory.high"))
                .unwrap()
                .trim(),
            (64 << 20).to_string()
        );
        assert_eq!(
            fs::read_to_string(agents.join("memory.max"))
                .unwrap()
                .trim(),
            (128 << 20).to_string()
        );
    }

    /// Временная служба и её ребёнок снимаются при любом исходе теста.
    struct Cleanup {
        name: String,
        unit: String,
        supervisor: Option<u32>,
    }

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = user_systemctl(&["stop", &self.unit]);
            if let Some(pid) = self.supervisor
                && let Some(pid) = rustix::process::Pid::from_raw(pid as i32)
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
            let _ = user_systemctl(&["reset-failed", &self.name]);
        }
    }

    #[derive(Debug)]
    struct Ready {
        main: u32,
        supervisor: u32,
        agents: String,
    }

    impl Ready {
        fn parse(text: &str) -> Self {
            let mut main = 0;
            let mut supervisor = 0;
            let mut agents = String::new();
            for line in text.lines() {
                if let Some(value) = line.strip_prefix("main ") {
                    main = value.trim().parse().expect("main pid");
                } else if let Some(value) = line.strip_prefix("supervisor ") {
                    supervisor = value.trim().parse().expect("supervisor pid");
                } else if let Some(value) = line.strip_prefix("agents ") {
                    agents = value.trim().to_owned();
                }
            }
            Self {
                main,
                supervisor,
                agents,
            }
        }
    }

    fn real_state() -> PathBuf {
        PathBuf::from(std::env::var_os("CANTERLOT_CGROUP_REAL_STATE").expect("state path"))
    }

    fn real_socket() -> PathBuf {
        PathBuf::from(std::env::var_os("CANTERLOT_CGROUP_REAL_SOCKET").expect("socket path"))
    }

    /// Тело временной службы: завести раскладку, при первом запуске оставить ребёнка в
    /// `agents`, сообщить о готовности и ждать остановки юнита.
    fn child_of_real_service(state: &Path, socket: &Path) {
        let proc_self = fs::read_to_string("/proc/self/cgroup").unwrap();
        let layout = setup(
            &RealCgroupFs,
            &proc_self,
            Path::new("/sys/fs/cgroup"),
            64 << 20,
            128 << 20,
        )
        .expect("a service with DelegateSubgroup=control");
        let marker = state.join("supervisor.pid");
        let supervisor = match fs::read_to_string(&marker)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
        {
            Some(pid) => pid,
            None => {
                // Ребёнок — стенд: его pid проверяет внешний тест, а убивает он же.
                #[allow(clippy::zombie_processes)]
                let child = std::process::Command::new("/bin/sleep")
                    .arg("600")
                    .spawn()
                    .expect("sleep");
                fs::write(layout.agents_procs(), child.id().to_string()).expect("join agents");
                fs::write(&marker, child.id().to_string()).expect("marker");
                child.id()
            }
        };
        let mut stream = UnixStream::connect(socket).expect("ready socket");
        use std::io::Write;
        let _ = writeln!(stream, "main {}", std::process::id());
        let _ = writeln!(stream, "supervisor {supervisor}");
        let _ = writeln!(stream, "agents {}", layout.agents.display());
        drop(stream);
        // Главный процесс службы живёт, пока тест не остановит юнит: SIGTERM его снимет.
        loop {
            std::thread::park();
        }
    }

    /// Ждём сообщение службы: сокет уже связан, служба подключается к нему сама.
    /// Приём идёт в отдельном потоке, чтобы молчащая служба не держала тест вечно.
    fn listen_for_ready(listener: &Arc<UnixListener>) -> String {
        use std::io::Read;
        let (tx, rx) = std::sync::mpsc::channel();
        let listener = Arc::clone(listener);
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let mut text = String::new();
            if stream.read_to_string(&mut text).is_ok() {
                let _ = tx.send(text);
            }
        });
        rx.recv_timeout(Duration::from_secs(30))
            .expect("the service does not report ready")
    }

    /// `systemctl --user` и `systemd-run --user` для теста; чужую службу не трогаем.
    fn systemd_command(program: &str, arguments: &[String]) -> bool {
        let mut command = std::process::Command::new(program);
        command.args(arguments);
        if std::env::var_os("XDG_RUNTIME_DIR").is_none() {
            // Тест запускают и из окружения без сеанса: пользовательский менеджер живёт
            // по обычному пути, его достаточно назвать.
            let uid = rustix::process::getuid().as_raw();
            let runtime = PathBuf::from(format!("/run/user/{uid}"));
            if runtime.is_dir() {
                command.env("XDG_RUNTIME_DIR", runtime);
            }
        }
        command.status().is_ok_and(|status| status.success())
    }

    fn user_systemctl(arguments: &[&str]) -> bool {
        let mut with_user = vec!["--user".to_owned()];
        with_user.extend(arguments.iter().map(|arg| (*arg).to_owned()));
        systemd_command("systemctl", &with_user)
    }
}
