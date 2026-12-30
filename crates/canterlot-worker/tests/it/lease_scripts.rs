//! Самообёртка `scripts/check.sh` и `scripts/check-web.sh` в аренду: какой вид аренды
//! выбирается и что делается без воркера. Сами проверки не запускаются: решение печатает
//! `CANTERLOT_LEASE_DRY=1`, перезапуск ловит поддельный бинарник воркера.

use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::{ffi::OsStrExt, fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use canterlot_worker::admission::{AdmissionFence, FENCE_ENV, FenceIdentity};
use canterlot_worker::lease;

fn repo() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

/// Бинарник, который знает `lease --help` и записывает аргументы `lease run`.
fn fake_worker(dir: &Path, knows_lease: bool) -> PathBuf {
    let path = dir.join(if knows_lease {
        "new-worker"
    } else {
        "old-worker"
    });
    let log = dir.join("argv");
    let body = if knows_lease {
        format!(
            "#!/bin/sh\nif [ \"$1 $2\" = \"lease --help\" ]; then exit 0; fi\nprintf '%s\\n' \"$@\" > {log:?}\n"
        )
    } else {
        "#!/bin/sh\necho \"error: unrecognized subcommand '$1'\" >&2\nexit 2\n".to_owned()
    };
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// Дом с пустым `~/.cargo/env`: `check.sh` подключает его до обёртки.
fn home_at(home: &Path) {
    std::fs::create_dir_all(home.join(".cargo")).unwrap();
    std::fs::write(home.join(".cargo/env"), "").unwrap();
}

/// Пустой дом: без установки воркера в `~/.local/opt/canterlot/current`.
fn empty_home() -> &'static Path {
    static HOME: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    HOME.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        home_at(dir.path());
        dir
    })
    .path()
}

/// Дом с установленным воркером, как у прод-юнита.
fn installed_home(dir: &Path, knows_lease: bool) -> PathBuf {
    let home = dir.join("home");
    home_at(&home);
    let bin = home.join(".local/opt/canterlot/releases/abc/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let worker = fake_worker(dir, knows_lease);
    std::fs::rename(worker, bin.join("canterlot-worker")).unwrap();
    std::os::unix::fs::symlink("releases/abc", home.join(".local/opt/canterlot/current")).unwrap();
    home
}

fn script(name: &str, args: &[&str], bin: Option<&Path>, env: &[(&str, &str)]) -> Command {
    let mut command = Command::new("bash");
    command
        .arg(repo().join("scripts").join(name))
        .args(args)
        .env_remove("CANTERLOT_LEASE_HELD")
        .env_remove("CANTERLOT_NO_LEASE")
        .env_remove("CANTERLOT_WORKER_BIN")
        // Без настоящего canterlot-worker на PATH и в доме.
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", empty_home());
    if let Some(bin) = bin {
        command.env("CANTERLOT_WORKER_BIN", bin);
    }
    for (key, value) in env {
        command.env(key, value);
    }
    command
}

fn dry(name: &str, args: &[&str], bin: Option<&Path>, env: &[(&str, &str)]) -> String {
    let out = script(name, args, bin, env)
        .env("CANTERLOT_LEASE_DRY", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{name} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("canterlot lease dry: "))
        .unwrap_or_else(|| panic!("{name} {args:?}: no decision in {stdout}"))
        .to_owned()
}

#[test]
fn check_scripts_pick_gate_only_for_all() {
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_worker(dir.path(), true);
    let cases: &[(&str, &[&str], &str)] = &[
        ("check.sh", &["--all"], "gate"),
        ("check.sh", &["--all", "--no-web"], "gate"),
        ("check.sh", &["--no-web"], "build"),
        ("check.sh", &[], "build"),
        ("check.sh", &["--fast"], "build"),
        ("check.sh", &["--fast", "-E", "binary(ws)"], "build"),
        ("check.sh", &["--base", "main"], "build"),
        ("check.sh", &["--fast", "--all"], "gate"),
        ("check-web.sh", &["--stack"], "build"),
        ("check-web.sh", &[], "build"),
        ("check-web.sh", &["--fast"], "build"),
        ("check-web.sh", &["--fast", "--base", "main"], "build"),
    ];
    for (name, args, kind) in cases {
        assert_eq!(
            dry(name, args, Some(&bin), &[]),
            format!("kind={kind} wrap=yes"),
            "{name} {args:?}"
        );
    }
}

#[test]
fn check_scripts_skip_or_fall_back_without_a_usable_worker() {
    let dir = tempfile::tempdir().unwrap();
    let new = fake_worker(dir.path(), true);
    let old = fake_worker(dir.path(), false);
    for (bin, env, want) in [
        (
            Some(&new),
            &[("CANTERLOT_LEASE_HELD", "outer")][..],
            "wrap=held",
        ),
        (
            Some(&new),
            &[("CANTERLOT_NO_LEASE", "1")][..],
            "wrap=disabled",
        ),
        (Some(&old), &[][..], "wrap=old-binary"),
        (None, &[][..], "wrap=no-binary"),
    ] {
        for name in ["check.sh", "check-web.sh"] {
            let decision = dry(name, &[], bin.map(PathBuf::as_path), env);
            assert!(decision.ends_with(want), "{name} {env:?}: {decision}");
        }
    }
}

#[test]
fn check_sh_reexecs_itself_under_lease_run() {
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_worker(dir.path(), true);
    let out = script("check.sh", &["--all"], Some(&bin), &[])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
    let check = repo().join("scripts/check.sh");
    assert_eq!(
        argv.lines().collect::<Vec<_>>(),
        [
            "lease",
            "run",
            "--kind",
            "gate",
            "--label",
            "check.sh --all",
            "--",
            "bash",
            check.to_str().unwrap(),
            "--all"
        ]
    );
    std::fs::remove_file(dir.path().join("argv")).unwrap();
    let out = script("check-web.sh", &["--stack"], Some(&bin), &[])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
    let web = repo().join("scripts/check-web.sh");
    assert_eq!(
        argv.lines().collect::<Vec<_>>(),
        [
            "lease",
            "run",
            "--kind",
            "build",
            "--label",
            "check-web.sh --stack",
            "--",
            "bash",
            web.to_str().unwrap(),
            "--stack"
        ]
    );
}

/// Без воркера скрипт идёт дальше с одной строкой и метит вложенные вызовы.
#[test]
fn fallback_prints_one_line_and_marks_nested_calls() {
    let dir = tempfile::tempdir().unwrap();
    let old = fake_worker(dir.path(), false);
    let lib = repo().join("scripts/lease.sh");
    for (bin, reason) in [(Some(&old), "has no lease subcommand"), (None, "not found")] {
        let mut command = Command::new("bash");
        command
            .arg("-c")
            .arg(format!(
                "source {lib:?}; lease_self_wrap build label true; echo \"after=$CANTERLOT_LEASE_HELD\""
            ))
            .env_remove("CANTERLOT_LEASE_HELD")
            .env_remove("CANTERLOT_NO_LEASE")
            .env_remove("CANTERLOT_WORKER_BIN")
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", empty_home());
        if let Some(bin) = bin {
            command.env("CANTERLOT_WORKER_BIN", bin);
        }
        let out = command.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), "after=unleased\n");
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(stderr.contains(reason), "{stderr}");
        assert!(stderr.contains("running without lease"), "{stderr}");
    }
}

/// Сессия без `CANTERLOT_WORKER_BIN` и без воркера в PATH находит установку воркера в доме.
#[test]
fn installed_worker_in_home_is_the_last_resort() {
    let dir = tempfile::tempdir().unwrap();
    let home = installed_home(dir.path(), true);
    let home = home.to_str().unwrap();
    for name in ["check.sh", "check-web.sh"] {
        assert_eq!(
            dry(name, &[], None, &[("HOME", home)]),
            "kind=build wrap=yes"
        );
        // Вложенный вызов и явный отказ по-прежнему важнее найденного бинарника.
        for (key, want) in [
            ("CANTERLOT_LEASE_HELD", "wrap=held"),
            ("CANTERLOT_NO_LEASE", "wrap=disabled"),
        ] {
            let decision = dry(name, &[], None, &[("HOME", home), (key, "1")]);
            assert!(decision.ends_with(want), "{name} {key}: {decision}");
        }
    }
    let out = script("check.sh", &["--fast"], None, &[("HOME", home)])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
    assert_eq!(
        argv.lines().take(4).collect::<Vec<_>>(),
        ["lease", "run", "--kind", "build"]
    );

    // Рабочий `CANTERLOT_WORKER_BIN` важнее дома; пропавший — нет.
    let old = installed_home(&dir.path().join("old"), false);
    let new = fake_worker(dir.path(), true);
    assert_eq!(
        dry(
            "check.sh",
            &[],
            Some(&new),
            &[("HOME", old.to_str().unwrap())]
        ),
        "kind=build wrap=yes"
    );
    assert_eq!(
        dry(
            "check.sh",
            &[],
            Some(&dir.path().join("gone")),
            &[("HOME", home)]
        ),
        "kind=build wrap=yes"
    );
    assert_eq!(
        dry(
            "check.sh",
            &[],
            Some(&dir.path().join("gone")),
            &[("HOME", old.to_str().unwrap())]
        ),
        "kind=build wrap=old-binary"
    );
}

/// Локальная обёртка скрипта при пропавшем сокете воркера сейчас запускает команду без аренды.
/// Характеризация границы для режима обслуживания: управляемый путь обязан закрыть этот
/// запуск до старта команды, а неуправляемая машина сохраняет прежнее поведение.
#[test]
fn local_wrapper_falls_back_unleased_when_the_worker_socket_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let lib = repo().join("scripts/lease.sh");
    let socket = dir.path().join("missing.sock");
    let out = Command::new("bash")
        .arg("-c")
        .arg(format!(
            "source {lib:?}; lease_self_wrap build label sh -c 'printf \"%s\" \"$CANTERLOT_LEASE_HELD\"'"
        ))
        .env_remove("CANTERLOT_LEASE_HELD")
        .env_remove("CANTERLOT_NO_LEASE")
        .env_remove("CANTERLOT_LEASE_DRY")
        .env_remove("XDG_RUNTIME_DIR")
        .env("CANTERLOT_WORKER_BIN", env!("CARGO_BIN_EXE_canterlot-worker"))
        .env("CANTERLOT_LEASE_SOCKET", &socket)
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", empty_home())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "unleased");
    assert!(stderr.contains("running without lease"), "{stderr}");
    assert!(stderr.contains("worker unreachable"), "{stderr}");
}

struct ChildGuard(std::process::Child);

impl ChildGuard {
    fn pid(&self) -> u32 {
        self.0.id()
    }
}

impl ChildGuard {
    fn assert_running_with(&self, root: &Path, args: &[&str]) {
        let pid = self.pid();
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline"))
            .unwrap_or_else(|error| panic!("process {pid} disappeared: {error}"));
        assert_eq!(
            cmdline,
            expected_cmdline(root, args),
            "process {pid} has unexpected cmdline"
        );
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .unwrap_or_else(|error| panic!("process {pid} disappeared: {error}"));
        let tail = stat
            .rsplit_once(')')
            .map(|(_, rest)| rest)
            .unwrap_or_else(|| panic!("process {pid} has invalid stat: {stat}"));
        let state = tail.split_whitespace().next().unwrap_or("");
        assert!(
            !matches!(state, "Z" | "X"),
            "process {pid} is no longer live (state {state})"
        );
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn long_lived_worker_path(root: &Path) -> PathBuf {
    root.join("opt/canterlot/releases/test/bin/canterlot-worker")
}

/// Готовит живой процесс с точной командной строкой: `/bin/sh` читает скрипт,
/// названный по args[0], и ждёт строку в stdin, оставаясь тем же pid.
fn alive_with_args(root: &Path, args: &[&str]) -> ChildGuard {
    let argv0 = long_lived_worker_path(root);
    if !argv0.exists() {
        std::fs::create_dir_all(argv0.parent().unwrap()).unwrap();
        std::fs::write(&argv0, b"").unwrap();
    }
    let script = root.join(args[0]);
    if !script.exists() {
        std::fs::write(&script, "echo ready\nread -r done\n").unwrap();
    }
    let mut command = Command::new("/bin/sh");
    command
        .arg0(&argv0)
        .current_dir(root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    let guard = ChildGuard(child);
    guard.assert_running_with(root, args);
    guard
}

fn alive_with_argv1(root: &Path, argv1: &str) -> ChildGuard {
    alive_with_args(root, &[argv1])
}

fn expected_cmdline(root: &Path, args: &[&str]) -> Vec<u8> {
    let mut bytes = long_lived_worker_path(root).as_os_str().as_bytes().to_vec();
    for arg in args {
        bytes.push(0);
        bytes.extend_from_slice(arg.as_bytes());
    }
    bytes.push(0);
    bytes
}

fn worker_activity(root: &Path) -> (Option<i32>, String) {
    let deploy = repo().join("scripts/deploy");
    let out = Command::new("bash")
        .arg("-c")
        .arg("source \"$1/lib.sh\"; worker_activity_under \"$2\" \"\"")
        .arg("_")
        .arg(deploy)
        .arg(root)
        .output()
        .unwrap();
    (
        out.status.code(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// Положительный контроль: оболочка задачи на месте действительно считается занятостью.
#[test]
fn job_shim_is_reported_as_worker_activity() {
    let root = tempfile::tempdir().unwrap();
    let shim = alive_with_argv1(root.path(), "job-shim");
    let (code, output) = worker_activity(root.path());
    shim.assert_running_with(root.path(), &["job-shim"]);
    assert_eq!(code, Some(0), "job-shim was not reported: {output}");
    assert!(output.contains(&shim.pid().to_string()), "{output}");
    assert!(output.contains("job-shim"), "{output}");
}

/// Красный тест для №11: отдельная локальная обёртка аренды под корнем воркера пока не
/// считается занятостью, поэтому окно/обслуживание может не увидеть её до старта команды.
#[test]
fn standalone_lease_wrapper_is_reported_as_worker_activity() {
    let root = tempfile::tempdir().unwrap();
    let lease = alive_with_argv1(root.path(), "lease");
    let (code, output) = worker_activity(root.path());
    lease.assert_running_with(root.path(), &["lease"]);
    assert_eq!(
        code,
        Some(0),
        "standalone `lease` wrapper under the worker root was not reported: {output}"
    );
    assert!(
        output.contains(&lease.pid().to_string()) && output.contains("lease"),
        "{output}"
    );
}

/// Фактический синтаксис обёртки `canterlot-worker lease run ...` под корнем воркера — занятость.
#[test]
fn lease_run_wrapper_under_root_is_reported_as_worker_activity() {
    let root = tempfile::tempdir().unwrap();
    let args = ["lease", "run", "--kind", "build", "--", "true"];
    let lease = alive_with_args(root.path(), &args);
    let (code, output) = worker_activity(root.path());
    lease.assert_running_with(root.path(), &args);
    assert_eq!(
        code,
        Some(0),
        "lease run wrapper was not reported: {output}"
    );
    assert!(
        output.contains(&lease.pid().to_string()) && output.contains("lease"),
        "{output}"
    );
}

/// Чужая корневая копия и похожие подкоманды не считаются локальной обёрткой этого воркера.
#[test]
fn lease_wrapper_elsewhere_and_decoys_are_not_worker_activity() {
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let foreign_args = ["lease", "run", "--kind", "build"];
    let status_args = ["lease", "status"];
    let decoy_args = ["run", "--label", "lease"];
    let foreign = alive_with_args(other.path(), &foreign_args);
    let status = alive_with_args(root.path(), &status_args);
    let decoy = alive_with_args(root.path(), &decoy_args);
    let (code, output) = worker_activity(root.path());
    foreign.assert_running_with(other.path(), &foreign_args);
    status.assert_running_with(root.path(), &status_args);
    decoy.assert_running_with(root.path(), &decoy_args);
    assert_eq!(code, Some(1), "unexpected activity: {output}");
    assert!(output.is_empty(), "{output}");
}

/// Управляемый запрет закрывает и обычную обёртку, и запасные пути без бинарника или
/// со старым бинарником; повреждённый файл тоже отказ, а не тихий запуск без аренды.
#[test]
fn managed_fence_blocks_wrapper_and_binary_fallbacks() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let installation = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000301").unwrap();
    let participant = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000302").unwrap();
    let fence = AdmissionFence::managed(&data, installation, participant);
    fence.initialize().unwrap();
    let old = fake_worker(dir.path(), false);
    let marker = dir.path().join("ran");
    let lib = repo().join("scripts/lease.sh");
    let make = |bin: Option<&Path>| {
        let mut command = Command::new("bash");
        command
            .arg("-c")
            .arg(format!(
                "set -e; source {lib:?}; lease_self_wrap build label true; touch '{}'",
                marker.display()
            ))
            .env_remove("CANTERLOT_LEASE_HELD")
            .env_remove("CANTERLOT_NO_LEASE")
            .env_remove("CANTERLOT_LEASE_DRY")
            .env_remove("CANTERLOT_WORKER_BIN")
            .env(FENCE_ENV, fence.path())
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", empty_home())
            .stdin(Stdio::null());
        if let Some(bin) = bin {
            command.env("CANTERLOT_WORKER_BIN", bin);
        }
        command
    };

    // Неактивный управляемый файл сохраняет прежний путь без воркера: обёртка вернулась,
    // и скрипт продолжил работу после неё.
    let open = make(None).output().unwrap();
    assert!(
        open.status.success(),
        "{}",
        String::from_utf8_lossy(&open.stderr)
    );
    assert!(marker.exists(), "inactive fence blocked fallback");
    std::fs::remove_file(&marker).unwrap();

    let identity = FenceIdentity::new(
        installation,
        participant,
        uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000303").unwrap(),
        1,
    );
    fence.begin(&identity).unwrap();
    for bin in [
        Some(Path::new(env!("CARGO_BIN_EXE_canterlot-worker"))),
        Some(old.as_path()),
        None,
    ] {
        let out = make(bin).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(75), "{bin:?}: {stderr}");
        assert!(!marker.exists(), "{bin:?}: command ran under fence");
        assert!(stderr.contains("admission"), "{bin:?}: {stderr}");
    }
    std::fs::write(fence.path(), b"{broken").unwrap();
    let out = make(None).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(75), "{stderr}");
    assert!(!marker.exists());
    assert!(stderr.contains("admission"), "{stderr}");
}

/// Запасной запуск управляемого скрипта регистрирует процесс-оболочку до продолжения
/// работы: begin видит его живым и не объявляет слив, а команда стартует только после
/// разрешённого продолжения.
#[test]
fn managed_script_fallback_is_registered_before_begin_and_drained_after_exit() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let installation = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000304").unwrap();
    let participant = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000305").unwrap();
    let fence = AdmissionFence::managed(&data, installation, participant);
    fence.initialize().unwrap();
    let identity = FenceIdentity::new(
        installation,
        participant,
        uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000306").unwrap(),
        1,
    );
    let marker = dir.path().join("script-done");
    let old = fake_worker(dir.path(), false);
    let lib = repo().join("scripts/lease.sh");
    let mut child = Command::new("bash")
        .arg("-c")
        .arg(format!(
            "set -e; source {lib:?}; lease_self_wrap build label true; echo ready; IFS= read -r line; touch '{}'; echo finished",
            marker.display()
        ))
        .env_remove("CANTERLOT_LEASE_HELD")
        .env_remove("CANTERLOT_NO_LEASE")
        .env_remove("CANTERLOT_LEASE_DRY")
        .env("CANTERLOT_WORKER_BIN", &old)
        .env(FENCE_ENV, fence.path())
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", empty_home())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "ready");

    let begun = fence.begin(&identity).unwrap();
    assert_eq!(
        begun.drain,
        canterlot_worker::admission::DrainState::Pending,
        "{begun:?}"
    );
    assert_eq!(begun.pending_fallbacks, 1, "{begun:?}");
    assert!(
        fence
            .release(&canterlot_worker::admission::FenceRelease {
                identity: identity.clone(),
                process_generation: fence.process_generation(),
                lease_generation: fence.lease_generation(),
            })
            .is_err()
    );
    assert!(!marker.exists());

    writeln!(child.stdin.as_mut().unwrap(), "go").unwrap();
    drop(child.stdin.take());
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let status = child.wait().unwrap();
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    assert!(status.success(), "{stderr}");
    assert!(marker.exists());
    assert!(rest.contains("finished"), "{rest}");
    assert_eq!(
        fence.drain().unwrap().drain,
        canterlot_worker::admission::DrainState::Drained
    );
}

/// Поддельная `CANTERLOT_LEASE_HELD` в постороннем процессе не обходит закрытый запрет.
#[test]
fn managed_fence_refuses_forged_held_script() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let installation = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000307").unwrap();
    let participant = uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000308").unwrap();
    let fence = AdmissionFence::managed(&data, installation, participant);
    fence.initialize().unwrap();
    fence
        .begin(&FenceIdentity::new(
            installation,
            participant,
            uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000309").unwrap(),
            1,
        ))
        .unwrap();
    let marker = dir.path().join("forged-script");
    let lib = repo().join("scripts/lease.sh");
    let out = Command::new("bash")
        .arg("-c")
        .arg(format!(
            "set -e; source {lib:?}; lease_self_wrap build label true; touch '{}'",
            marker.display()
        ))
        .env("CANTERLOT_LEASE_HELD", "forged-lease")
        .env_remove("CANTERLOT_NO_LEASE")
        .env_remove("CANTERLOT_LEASE_DRY")
        .env(
            "CANTERLOT_WORKER_BIN",
            env!("CARGO_BIN_EXE_canterlot-worker"),
        )
        .env(FENCE_ENV, fence.path())
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", empty_home())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(75), "{stderr}");
    assert!(!marker.exists());
    assert!(stderr.contains("admission"), "{stderr}");
}

/// Устаревшая/унаследованная метка HELD на открытом управляемом запрете не обходит
/// учёт: оболочка регистрирует свой процесс до продолжения, и begin видит её живой.
#[test]
fn managed_open_held_script_is_registered_before_begin_and_waits_for_exit() {
    for held in ["unleased", "outer"] {
        for old_bin in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let data = dir.path().join("data");
            std::fs::create_dir(&data).unwrap();
            let installation =
                uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000310").unwrap();
            let participant =
                uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000311").unwrap();
            let fence = AdmissionFence::managed(&data, installation, participant);
            fence.initialize().unwrap();
            let identity = FenceIdentity::new(
                installation,
                participant,
                uuid::Uuid::parse_str("00000000-0000-7000-8000-000000000312").unwrap(),
                1,
            );
            let marker = dir.path().join("held-script");
            let lib = repo().join("scripts/lease.sh");
            let old = fake_worker(dir.path(), false);
            let mut command = Command::new("bash");
            command
                .arg("-c")
                .arg(format!(
                    "set -e; source {lib:?}; lease_self_wrap build label true; echo ready; IFS= read -r line; touch '{}'; echo finished",
                    marker.display()
                ))
                .env(lease::HELD_ENV, held)
                .env_remove("CANTERLOT_NO_LEASE")
                .env_remove("CANTERLOT_LEASE_DRY")
                .env_remove("CANTERLOT_WORKER_BIN")
                .env(FENCE_ENV, fence.path())
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", empty_home())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if old_bin {
                command.env("CANTERLOT_WORKER_BIN", &old);
            }
            let mut child = command.spawn().unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            stdout.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "ready", "held={held} old_bin={old_bin}");

            let begun = fence.begin(&identity).unwrap();
            assert_eq!(
                begun.drain,
                canterlot_worker::admission::DrainState::Pending,
                "held={held} old_bin={old_bin}: {begun:?}"
            );
            assert_eq!(
                begun.pending_fallbacks, 1,
                "held={held} old_bin={old_bin}: {begun:?}"
            );
            assert!(
                fence
                    .release(&canterlot_worker::admission::FenceRelease {
                        identity: identity.clone(),
                        process_generation: fence.process_generation(),
                        lease_generation: fence.lease_generation(),
                    })
                    .is_err()
            );
            assert!(!marker.exists());

            writeln!(child.stdin.as_mut().unwrap(), "go").unwrap();
            drop(child.stdin.take());
            let mut rest = String::new();
            stdout.read_to_string(&mut rest).unwrap();
            let status = child.wait().unwrap();
            let mut stderr = String::new();
            std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
            assert!(status.success(), "held={held} old_bin={old_bin}: {stderr}");
            assert!(marker.exists());
            assert!(rest.contains("finished"), "{rest}");
            assert_eq!(
                fence.drain().unwrap().drain,
                canterlot_worker::admission::DrainState::Drained
            );
        }
    }
}
