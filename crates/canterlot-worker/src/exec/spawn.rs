use std::{
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use canterlot_proto::{
    limits::IPC_PROTOCOL_VERSION,
    worker::ipc::{
        Attach, Attached, ControlToSupervisor, SupervisorToControl, control_to_supervisor as down,
        supervisor_to_control as up,
    },
};
use tokio::{
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    time::{sleep, timeout},
};
use uuid::Uuid;

use super::ExecError;
use crate::{
    config::{SupervisorPeriods, SupervisorTimers},
    supervisor::ipc::{IpcError, read_message, validate_socket_path, write_message},
};

pub(super) struct Prepared {
    pub dir: PathBuf,
    pub secret: [u8; 32],
    pub socket: PathBuf,
}

pub(super) struct Linked {
    pub read: OwnedReadHalf,
    pub write: OwnedWriteHalf,
    pub attached: Attached,
}

pub(super) struct Spawned(Option<tokio::process::Child>);

impl Spawned {
    pub fn id(&self) -> Option<u32> {
        self.0.as_ref().and_then(tokio::process::Child::id)
    }

    pub async fn kill(&mut self) -> std::io::Result<()> {
        if let Some(child) = &mut self.0 {
            child.kill().await?;
        }
        Ok(())
    }

    pub fn detach(mut self) {
        if let Some(mut child) = self.0.take() {
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
        }
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.start_kill();
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
        }
    }
}

fn private_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(content)?;
    file.sync_all()
}

fn millis(value: Duration) -> String {
    format!("\"{}ms\"", value.as_millis())
}

/// Путь сокета IPC: общий каталог runtime или каталог исполнения.
pub(crate) fn socket_path(
    data_dir: &Path,
    execution_id: Uuid,
    runtime_dir: Option<&Path>,
) -> Result<PathBuf, ExecError> {
    let socket = match runtime_dir {
        Some(runtime) => runtime
            .join("canterlot")
            .join(format!("{execution_id}.sock")),
        None => data_dir
            .join("executions")
            .join(execution_id.to_string())
            .join("ipc.sock"),
    };
    validate_socket_path(&socket)?;
    Ok(socket)
}

/// Базовая часть spec.toml до вставки таблиц адаптеров: поля исполнения, timers,
/// сокет и общий кэш проб версий CLI. Отсюда же берёт её публичный сборщик спек.
pub(crate) fn base_spec_toml(
    execution_id: Uuid,
    generation: u64,
    conversation_id: Uuid,
    agent_nice: u32,
    timers: &SupervisorTimers,
    socket: &Path,
    version_cache: &Path,
) -> String {
    let core = format!(
        "execution_id = \"{execution_id}\"\ngeneration = {generation}\nconversation_id = \"{conversation_id}\"\nprotocol_version = {IPC_PROTOCOL_VERSION}\nagent_nice = {agent_nice}\n\n[timers]\nattach_wait = {}\nready_deadline = {}\ntransmit_deadline = {}\ncli_version_probe = {}\nstop_grace = {}\nstop_retry = {}\n",
        millis(timers.attach_wait),
        millis(timers.ready_deadline),
        millis(timers.transmit_deadline),
        millis(timers.cli_version_probe),
        millis(timers.stop_grace),
        millis(timers.stop_retry),
    );
    let socket_spec = toml::Value::String(socket.to_string_lossy().into_owned()).to_string();
    let cache_spec = toml::Value::String(version_cache.to_string_lossy().into_owned()).to_string();
    // Таблица периодов только у тестов: сопровождение прежнего выпуска отвергает
    // незнакомый ключ, поэтому боевая спека её не содержит.
    let periods = if timers.periods == SupervisorPeriods::default() {
        String::new()
    } else {
        format!(
            "\n[periods]\ngroup_record = {}\nsocket_check = {}\n",
            millis(timers.periods.group_record),
            millis(timers.periods.socket_check)
        )
    };
    format!("ipc_socket = {socket_spec}\nversion_cache = {cache_spec}\n{core}{periods}")
}

/// Готовит каталог исполнения и пишет уже собранную `supervisor_spec_toml` приватным файлом.
pub(super) fn prepare(
    data_dir: &Path,
    identity: (u64, u64),
    execution_id: Uuid,
    runtime_dir: Option<&Path>,
    spec: &str,
) -> Result<Prepared, ExecError> {
    let socket = socket_path(data_dir, execution_id, runtime_dir)?;
    if let Some(runtime) = runtime_dir {
        let path = runtime.join("canterlot");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)?;
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_dir()
            || metadata.permissions().mode() & 0o077 != 0
            || metadata.uid() != rustix::process::getuid().as_raw()
        {
            return Err(IpcError::Directory.into());
        }
    }
    let root = data_dir.join("executions");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)?;
    fs::File::open(data_dir)?.sync_all()?;
    let dir = root.join(execution_id.to_string());
    super::retired::publish_preparation(data_dir, identity, execution_id)?;
    let secret: [u8; 32] = rand::random();
    private_file(&dir.join("secret"), &secret)?;
    private_file(&dir.join("spec.toml"), spec.as_bytes())?;
    fs::File::open(&dir)?.sync_all()?;
    Ok(Prepared {
        dir,
        secret,
        socket,
    })
}

fn build_jobs_env(configured: Option<u32>, inherited: Option<&OsStr>) -> Option<String> {
    if inherited.is_some() {
        return None;
    }
    configured.map(|jobs| jobs.max(1).to_string())
}

pub(super) struct WorkerPaths<'a> {
    pub(super) lease_socket: Option<&'a Path>,
    pub(super) admission_fence: Option<&'a Path>,
    pub(super) worker_bin: &'a Path,
}

/// Сопровождение запускается отдельным процессом без привязки к жизни этого; ждём его только ради zombie.
pub(super) fn spawn_supervisor(
    exe: &Path,
    dir: &Path,
    configured_build_jobs: Option<u32>,
    paths: WorkerPaths<'_>,
    test_go_execution: bool,
    test_go_native_execution: bool,
) -> std::io::Result<Spawned> {
    let WorkerPaths {
        lease_socket,
        admission_fence,
        worker_bin,
    } = paths;
    let build_jobs = build_jobs_env(
        configured_build_jobs,
        std::env::var_os("CARGO_BUILD_JOBS").as_deref(),
    );
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(dir.join("supervisor.log"));
    // Повтор при ETXTBSY: обёртка супервизора пишется тестом прямо перед запуском.
    let child = crate::adapter::spawn_with_retry_sync(|| {
        let (stdout, stderr) = match &log {
            Ok(file) => (
                Stdio::from(file.try_clone()?),
                Stdio::from(file.try_clone()?),
            ),
            Err(_) => (Stdio::null(), Stdio::null()),
        };
        let mut command = tokio::process::Command::new(exe);
        command
            .arg("supervise")
            .arg("--exec-dir")
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .kill_on_drop(false);
        if let Some(value) = &build_jobs {
            command.env("CARGO_BUILD_JOBS", value);
        }
        // Сопровождение передаёт их CLI через `prepare_command` рядом с меткой группы.
        // Бинарник нужен и без пути сокета: клиент аренды найдёт сокет в `XDG_RUNTIME_DIR`.
        if let Some(socket) = lease_socket {
            command.env(crate::containment::LEASE_SOCKET_ENV, socket);
        }
        if let Some(fence) = admission_fence {
            command.env(crate::containment::ADMISSION_FENCE_ENV, fence);
        }
        command.env(crate::containment::WORKER_BIN_ENV, worker_bin);
        #[cfg(feature = "test-seams")]
        {
            command.env_remove("CANTERLOT_TEST_SEAMS_GO_EXECUTION");
            command.env_remove("CANTERLOT_TEST_SEAMS_GO_NATIVE_EXECUTION");
            if test_go_execution {
                command.env("CANTERLOT_TEST_SEAMS_GO_EXECUTION", "1");
            }
            if test_go_native_execution {
                command.env("CANTERLOT_TEST_SEAMS_GO_NATIVE_EXECUTION", "1");
            }
        }
        #[cfg(not(feature = "test-seams"))]
        let _ = (test_go_execution, test_go_native_execution);
        // Сопровождение само войдёт в подcgroup агентов до запуска CLI: воркер не успевает
        // записать pid после `spawn`, а дерево CLI должно целиком попасть под предел.
        if let Some(procs) = crate::machine::cgroup_isolation::agents_procs() {
            command.env(crate::machine::cgroup_isolation::AGENTS_PROCS_ENV, procs);
        }
        command.spawn()
    })?;
    // Дерево агента умирает под OOM раньше воркера. Значение наследуют CLI и все его
    // потомки; сам процесс сопровождения повторяет запись при старте, закрывая окно
    // между `spawn` и этой строкой.
    if let Some(pid) = child.id()
        && let Err(error) = crate::containment::lower_oom_priority(pid)
    {
        tracing::debug!(pid, reason = %error, "supervisor keeps the default oom score");
    }
    Ok(Spawned(Some(child)))
}

pub(super) async fn connect_attach(
    socket: &Path,
    secret: &[u8],
    execution_id: Uuid,
    generation: u64,
    expected_pid: Option<u32>,
    wait: Option<Duration>,
) -> Result<Linked, ExecError> {
    connect_attach_negotiated(
        socket,
        secret,
        execution_id,
        generation,
        expected_pid,
        wait,
        canterlot_proto::release::ReleaseGates::RELEASE,
    )
    .await
    .map(|(linked, _)| linked)
}

// Результат согласования передаётся вместе с тем же сокетом. Старые
// подключения и повторное прикрепление сверку не предлагают.
pub(super) async fn connect_attach_negotiated(
    socket: &Path,
    secret: &[u8],
    execution_id: Uuid,
    generation: u64,
    expected_pid: Option<u32>,
    wait: Option<Duration>,
    gates: canterlot_proto::release::ReleaseGates,
) -> Result<(Linked, Option<bool>), ExecError> {
    #[cfg(feature = "test-seams")]
    let reconcile = (gates
        == canterlot_proto::release::ReleaseGates::tests_with_go_native_execution())
    .then_some(true);
    #[cfg(not(feature = "test-seams"))]
    let reconcile = {
        let _ = gates;
        None
    };
    let started = tokio::time::Instant::now();
    let connect = async {
        loop {
            match UnixStream::connect(&socket).await {
                Ok(stream) => return Ok(stream),
                Err(_) if wait.is_some() => sleep(Duration::from_millis(20)).await,
                Err(error) => return Err(error),
            }
        }
    };
    let deadline = started + wait.unwrap_or(Duration::from_secs(5));
    let stream = match wait {
        Some(limit) => timeout(limit, connect)
            .await
            .map_err(|_| ExecError::AttachTimeout)??,
        None => connect.await.inspect_err(|error| {
            tracing::debug!(%execution_id, error_kind = ?error.kind(), "supervisor socket connect failed");
        })?,
    };
    let peer = stream.peer_cred()?;
    tracing::debug!(
        %execution_id,
        peer_pid = ?peer.pid(),
        ?expected_pid,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "supervisor socket connected"
    );
    if peer.uid() != rustix::process::getuid().as_raw() {
        return Err(ExecError::Verify("ipc_uid"));
    }
    if let Some(pid) = expected_pid
        && peer.pid().and_then(|p| u32::try_from(p).ok()) != Some(pid)
    {
        return Err(ExecError::Verify("ipc_peer"));
    }
    let (mut read, mut write) = stream.into_split();
    let attach = ControlToSupervisor {
        msg: Some(down::Msg::Attach(Attach {
            go_native_input_reconcile_v1: reconcile,
            protocol_version: IPC_PROTOCOL_VERSION,
            secret: secret.to_vec(),
            execution_id: execution_id.to_string(),
            generation,
        })),
    };
    write_message(&mut write, &attach).await?;
    let reply: SupervisorToControl = tokio::time::timeout_at(deadline, read_message(&mut read))
        .await
        .map_err(|_| ExecError::AttachTimeout)
        .inspect_err(|_| {
            tracing::debug!(
                %execution_id,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "supervisor attach reply timed out"
            );
        })??;
    let Some(up::Msg::Attached(attached)) = reply.msg else {
        return Err(ExecError::Verify("attach_reply"));
    };
    Ok((
        Linked {
            read,
            write,
            attached,
        },
        reconcile,
    ))
}

#[cfg(test)]
mod tests {
    use super::{WorkerPaths, build_jobs_env, spawn_supervisor};

    #[test]
    fn periods_table_is_written_only_for_non_default_periods() {
        use crate::config::{SupervisorPeriods, SupervisorTimers};
        use crate::supervisor::SupervisorSpec;
        use std::{path::Path, time::Duration};
        let spec = |timers: &SupervisorTimers| {
            super::base_spec_toml(
                uuid::Uuid::nil(),
                1,
                uuid::Uuid::nil(),
                0,
                timers,
                Path::new("/srv/ipc.sock"),
                Path::new("/srv/cache.json"),
            )
        };
        // Боевая спека та же, что читает сопровождение прежнего выпуска.
        let prod = spec(&SupervisorTimers::default());
        assert!(!prod.contains("periods"), "{prod}");
        let parsed: SupervisorSpec = toml::from_str(&prod).unwrap();
        assert_eq!(parsed.periods, SupervisorPeriods::default());
        let short = SupervisorTimers {
            periods: SupervisorPeriods {
                group_record: Duration::from_millis(100),
                socket_check: Duration::from_millis(200),
            },
            ..SupervisorTimers::default()
        };
        let parsed: SupervisorSpec = toml::from_str(&spec(&short)).unwrap();
        assert_eq!(parsed.periods.group_record, Duration::from_millis(100));
        assert_eq!(parsed.periods.socket_check, Duration::from_millis(200));
    }

    #[test]
    fn cargo_build_jobs_defaults_but_never_overrides_the_parent() {
        assert_eq!(build_jobs_env(Some(6), None).as_deref(), Some("6"));
        assert_eq!(build_jobs_env(Some(6), Some("12".as_ref())), None);
        assert_eq!(
            build_jobs_env(None, None),
            None,
            "without a resolved default cargo keeps its own choice"
        );
    }

    #[tokio::test]
    async fn spawn_proceeds_with_null_stdio_when_supervisor_log_cannot_be_opened() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("supervisor.log")).unwrap();
        let child = spawn_supervisor(
            std::path::Path::new("/bin/true"),
            directory.path(),
            Some(1),
            WorkerPaths {
                lease_socket: None,
                admission_fence: None,
                worker_bin: std::path::Path::new("/bin/true"),
            },
            false,
            false,
        );
        assert!(child.is_ok(), "{:?}", child.err());
        drop(child);
    }

    #[tokio::test]
    async fn supervisor_tree_starts_with_a_low_oom_priority() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("fake-supervisor");
        std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut child = spawn_supervisor(
            &script,
            directory.path(),
            Some(1),
            WorkerPaths {
                lease_socket: None,
                admission_fence: None,
                worker_bin: &script,
            },
            false,
            false,
        )
        .unwrap();
        let pid = child.id().expect("supervisor pid");
        let value = std::fs::read_to_string(format!("/proc/{pid}/oom_score_adj")).unwrap();
        assert_eq!(
            value.trim(),
            "500",
            "the agent tree is killed before the worker under OOM"
        );
        child.kill().await.unwrap();
    }
}
