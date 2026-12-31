//! Локальный Unix-сокет установщика и клиент `maintenance-rpc` для внутреннего
//! координатора обслуживания.
//!
//! Граница доверия — выделенный uid/gid хаба установщика (в образе `980:980`):
//! хаб и клиент запускаются от одного и того же uid, ядро проверяет `UID` обоих
//! концов соединения до обмена данными, а каталог сокета (0700) и сам сокет (0600)
//! принадлежат только этому uid. Других учётных данных, портов, аргументов с
//! пользовательскими данными и переменных окружения нет: клиент читает один
//! строгий JSON-запрос из stdin и печатает один проверенный JSON-ответ в stdout.
//!
//! Каталог берётся тем же путём `installer_record_store_dir`, что и у записи
//! обслуживания, и заканчивается фиксированным коротким частным каталогом
//! `.maintenance-rpc`; путь сокета клиенту не передаётся. Рядом лежит отдельный
//! замок времени жизни сервера: только под ним удаляется оставшийся от прежнего
//! запуска свой сокет, а при остановке сокет убирается лишь при совпадении inode.

use std::{
    fs::File,
    io::{self, Read as _},
    os::{
        fd::{AsFd as _, AsRawFd as _, BorrowedFd, OwnedFd},
        unix::net::UnixListener as StdUnixListener,
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use canterlot_proto::job_quiet;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{
        AtFlags, CWD, FileType, FlockOperation, Mode, OFlags, ResolveFlags, Stat, chmod, fchmod,
        flock, fstat, mkdirat, openat, openat2, statat, unlinkat,
    },
    io::{Errno, read as fd_read, write as fd_write},
    net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect as unix_connect,
        socket_with,
    },
    process::geteuid,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    sync::Semaphore,
    task::JoinSet,
    time::{timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    config::{DeploymentKind, HubConfig},
    installation::Installation,
    maintenance::{MaintenanceOwner, TerminalOutcome},
    maintenance_coordinator::{
        CoordinatorActive, CoordinatorBlocker, CoordinatorError, MaintenanceCoordinator,
        OperationRequest, PreparePbsOutcome,
    },
    maintenance_external::{
        DeploymentTarget, ExternalPhase, OperationBinding, PbsSnapshotReceipt, PinnedSnapshot,
        ReconciledRecord, ReconciliationEvidence, RollbackEvidence, SnapshotAttempt,
        check_receipt_for_attempt, validate_binding, validate_reconciled, validate_target,
    },
    maintenance_startup::installer_record_store_dir_for,
    session::Registry,
};

pub const TRANSPORT_DIR: &str = ".maintenance-rpc";
pub const TRANSPORT_SOCKET: &str = "rpc.sock";
pub const TRANSPORT_LOCK: &str = "lifetime.lock";
pub const MAX_REQUEST_BYTES: usize = 128 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 256 * 1024;

const PROTOCOL_VERSION: u32 = 1;
const MAX_CONFIG_BYTES: usize = 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
const CLIENT_RESPONSE_WAIT: Duration = Duration::from_secs(125);
const DIAGNOSTIC_TIMEOUT: Duration = Duration::from_secs(1);
const PIPE_CHUNK_BYTES: usize = 1024;
const MAX_CONNECTIONS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportError {
    UnsupportedDeployment,
    LayoutInvalid,
    StoreUnsafe,
    DirUnsafe,
    LockUnsafe,
    SocketUnsafe,
    Busy,
    Unavailable,
    PeerRejected,
    ProtocolInvalid,
    ProtocolTooLarge,
    Shutdown,
    Io,
    TaskFailed,
    Coordinator(CoordinatorError),
}

impl TransportError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::UnsupportedDeployment => "transport_unsupported_deployment",
            Self::LayoutInvalid => "transport_layout_invalid",
            Self::StoreUnsafe => "transport_store_unsafe",
            Self::DirUnsafe => "transport_dir_unsafe",
            Self::LockUnsafe => "transport_lock_unsafe",
            Self::SocketUnsafe => "transport_socket_unsafe",
            Self::Busy => "transport_busy",
            Self::Unavailable => "transport_unavailable",
            Self::PeerRejected => "transport_peer_rejected",
            Self::ProtocolInvalid => "transport_protocol_invalid",
            Self::ProtocolTooLarge => "transport_protocol_too_large",
            Self::Shutdown => "transport_shutting_down",
            Self::Io => "transport_io",
            Self::TaskFailed => "transport_task_failed",
            Self::Coordinator(error) => error.code(),
        }
    }
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for TransportError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportLayout {
    store_dir: PathBuf,
}

impl TransportLayout {
    /// `None` для `manual` и `compose`: их запуск транспорт не включает и не меняет.
    pub fn from_hub_config(config: &HubConfig) -> Result<Option<Self>, TransportError> {
        if config.deployment.kind != DeploymentKind::Installer {
            return Ok(None);
        }
        let store_dir =
            installer_record_store_dir_for(config.deployment.kind, &config.attachments.blob_dir)
                .map_err(|_| TransportError::LayoutInvalid)?;
        Ok(Some(Self { store_dir }))
    }

    pub fn store_dir(&self) -> &Path {
        &self.store_dir
    }

    pub fn dir(&self) -> PathBuf {
        self.store_dir.join(TRANSPORT_DIR)
    }

    pub fn socket(&self) -> PathBuf {
        self.dir().join(TRANSPORT_SOCKET)
    }

    pub fn lock(&self) -> PathBuf {
        self.dir().join(TRANSPORT_LOCK)
    }

    /// Собирает координатор в этом процессе и привязывает сокет до отметки старта.
    pub async fn bind_server(
        self,
        pool: PgPool,
        registry: Registry,
        installation: Installation,
    ) -> Result<MaintenanceTransportServer, TransportError> {
        let coordinator = MaintenanceCoordinator::new_for_installer(
            pool,
            registry.clone(),
            self.store_dir.clone(),
            installation,
        )
        .await
        .map_err(TransportError::Coordinator)?;
        MaintenanceTransportServer::bind(coordinator, registry, self).await
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameError {
    TooLarge,
    Timeout,
    Io,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FdReadError {
    TooLarge,
    Timeout,
    Io,
}

fn poll_fd(fd: BorrowedFd<'_>, events: PollFlags, deadline: Instant) -> Result<bool, ()> {
    loop {
        let now = Instant::now();
        let Some(remaining) = deadline.checked_duration_since(now) else {
            return Ok(false);
        };
        if remaining.is_zero() {
            return Ok(false);
        }
        let timeout = Timespec {
            tv_sec: i64::try_from(remaining.as_secs()).unwrap_or(i64::MAX),
            tv_nsec: i64::from(remaining.subsec_nanos()),
        };
        let mut fds = [PollFd::from_borrowed_fd(fd, events)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => continue,
            Ok(_) => {
                if fds[0].revents().contains(PollFlags::NVAL) {
                    return Err(());
                }
                return Ok(true);
            }
            Err(Errno::INTR) => continue,
            Err(_) => return Err(()),
        }
    }
}

fn read_fd_bounded(
    fd: BorrowedFd<'_>,
    max: usize,
    deadline: Instant,
) -> Result<Vec<u8>, FdReadError> {
    let mut out = Vec::new();
    let mut chunk = [0u8; PIPE_CHUNK_BYTES];
    loop {
        match poll_fd(fd, PollFlags::IN, deadline) {
            Ok(true) => {}
            Ok(false) => return Err(FdReadError::Timeout),
            Err(()) => return Err(FdReadError::Io),
        }
        match fd_read(fd, &mut chunk[..]) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len().saturating_add(n) > max {
                    return Err(FdReadError::TooLarge);
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Err(Errno::INTR) | Err(Errno::AGAIN) => continue,
            Err(_) => return Err(FdReadError::Io),
        }
    }
}

fn write_fd_bounded(fd: BorrowedFd<'_>, parts: &[&[u8]], deadline: Instant) -> Result<(), ()> {
    for mut part in parts.iter().copied() {
        while !part.is_empty() {
            if !poll_fd(fd, PollFlags::OUT, deadline)? {
                return Err(());
            }
            let len = part.len().min(PIPE_CHUNK_BYTES);
            match fd_write(fd, &part[..len]) {
                Ok(0) => return Err(()),
                Ok(n) => part = &part[n..],
                Err(Errno::INTR) | Err(Errno::AGAIN) => continue,
                Err(_) => return Err(()),
            }
        }
    }
    Ok(())
}

fn write_stderr_code(code: &str) {
    let stderr = std::io::stderr();
    let deadline = Instant::now() + DIAGNOSTIC_TIMEOUT;
    let _ = write_fd_bounded(
        stderr.as_fd(),
        &[b"maintenance-rpc: ", code.as_bytes(), b"\n"],
        deadline,
    );
}

fn uncertain_exit() -> u8 {
    write_stderr_code("uncertain_delivery");
    4
}

async fn read_response_frame(stream: &mut UnixStream) -> Result<Vec<u8>, FrameError> {
    let first_deadline = tokio::time::Instant::now() + CLIENT_RESPONSE_WAIT;
    let mut frame_deadline = None;
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let deadline = frame_deadline.unwrap_or(first_deadline);
        match timeout_at(deadline, stream.read(&mut chunk)).await {
            Err(_) => return Err(FrameError::Timeout),
            Ok(Err(_)) => return Err(FrameError::Io),
            Ok(Ok(0)) => return Ok(out),
            Ok(Ok(n)) => {
                if out.len().saturating_add(n) > MAX_RESPONSE_BYTES {
                    return Err(FrameError::TooLarge);
                }
                out.extend_from_slice(&chunk[..n]);
                if frame_deadline.is_none() {
                    frame_deadline = Some(tokio::time::Instant::now() + IO_TIMEOUT);
                }
            }
        }
    }
}

async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> Result<Vec<u8>, FrameError> {
    let read = async {
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = reader.read(&mut chunk).await.map_err(|_| FrameError::Io)?;
            if n == 0 {
                return Ok(out);
            }
            if out.len().saturating_add(n) > max {
                return Err(FrameError::TooLarge);
            }
            out.extend_from_slice(&chunk[..n]);
        }
    };
    match timeout(IO_TIMEOUT, read).await {
        Ok(result) => result,
        Err(_) => Err(FrameError::Timeout),
    }
}

fn same_inode(left: &Stat, right: &Stat) -> bool {
    left.st_dev == right.st_dev && left.st_ino == right.st_ino
}

fn valid_store_dir(stat: &Stat, expected_uid: u32) -> bool {
    let mode = stat.st_mode & 0o7777;
    FileType::from_raw_mode(stat.st_mode) == FileType::Directory
        && stat.st_uid == expected_uid
        && (mode == 0o750 || mode == 0o700)
}

fn valid_private_dir(stat: &Stat, expected_uid: u32) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::Directory
        && stat.st_uid == expected_uid
        && (stat.st_mode & 0o7777) == 0o700
}

fn valid_lock_file(stat: &Stat, expected_uid: u32) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
        && stat.st_uid == expected_uid
        && stat.st_nlink == 1
        && (stat.st_mode & 0o7777) == 0o600
}

fn valid_socket_identity(stat: &Stat, expected_uid: u32) -> bool {
    FileType::from_raw_mode(stat.st_mode) == FileType::Socket
        && stat.st_uid == expected_uid
        && stat.st_nlink == 1
}

fn valid_socket(stat: &Stat, expected_uid: u32) -> bool {
    valid_socket_identity(stat, expected_uid) && (stat.st_mode & 0o7777) == 0o600
}

fn open_store_dir(store_dir: &Path, expected_uid: u32) -> Result<OwnedFd, TransportError> {
    let fd = openat2(
        CWD,
        store_dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )
    .map_err(|error| match error {
        Errno::NOENT | Errno::LOOP | Errno::NOTDIR => TransportError::StoreUnsafe,
        _ => TransportError::Io,
    })?;
    let stat = fstat(&fd).map_err(|_| TransportError::Io)?;
    if !valid_store_dir(&stat, expected_uid) {
        return Err(TransportError::StoreUnsafe);
    }
    Ok(fd)
}

fn open_existing_child(
    store_fd: &OwnedFd,
    before: &Stat,
    expected_uid: u32,
) -> Result<OwnedFd, TransportError> {
    if !valid_private_dir(before, expected_uid) {
        return Err(TransportError::DirUnsafe);
    }
    let fd = openat(
        store_fd,
        TRANSPORT_DIR,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| match error {
        Errno::LOOP | Errno::NOTDIR => TransportError::DirUnsafe,
        _ => TransportError::Io,
    })?;
    let after = fstat(&fd).map_err(|_| TransportError::Io)?;
    if !valid_private_dir(&after, expected_uid) || !same_inode(before, &after) {
        return Err(TransportError::DirUnsafe);
    }
    Ok(fd)
}

fn ensure_child_dir(store_fd: &OwnedFd, expected_uid: u32) -> Result<OwnedFd, TransportError> {
    match statat(store_fd, TRANSPORT_DIR, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => open_existing_child(store_fd, &stat, expected_uid),
        Err(Errno::NOENT) => {
            match mkdirat(store_fd, TRANSPORT_DIR, Mode::from_bits_truncate(0o700)) {
                Ok(()) => {
                    let fd = openat(
                        store_fd,
                        TRANSPORT_DIR,
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )
                    .map_err(|_| TransportError::Io)?;
                    fchmod(&fd, Mode::from_raw_mode(0o700)).map_err(|_| TransportError::Io)?;
                    let stat = fstat(&fd).map_err(|_| TransportError::Io)?;
                    if !valid_private_dir(&stat, expected_uid) {
                        return Err(TransportError::DirUnsafe);
                    }
                    Ok(fd)
                }
                Err(Errno::EXIST) => {
                    let stat = statat(store_fd, TRANSPORT_DIR, AtFlags::SYMLINK_NOFOLLOW)
                        .map_err(|_| TransportError::Io)?;
                    open_existing_child(store_fd, &stat, expected_uid)
                }
                Err(_) => Err(TransportError::Io),
            }
        }
        Err(_) => Err(TransportError::Io),
    }
}

fn open_lifetime_lock(child_fd: &OwnedFd, expected_uid: u32) -> Result<File, TransportError> {
    let existing = match statat(child_fd, TRANSPORT_LOCK, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => {
            if !valid_lock_file(&stat, expected_uid) {
                return Err(TransportError::LockUnsafe);
            }
            Some(stat)
        }
        Err(Errno::NOENT) => None,
        Err(_) => return Err(TransportError::Io),
    };
    let file = match existing {
        Some(_) => {
            let fd = openat(
                child_fd,
                TRANSPORT_LOCK,
                OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(|error| match error {
                Errno::LOOP | Errno::ISDIR | Errno::NOTDIR => TransportError::LockUnsafe,
                _ => TransportError::Io,
            })?;
            File::from(fd)
        }
        None => match openat(
            child_fd,
            TRANSPORT_LOCK,
            OFlags::RDWR
                | OFlags::CREATE
                | OFlags::EXCL
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC
                | OFlags::NONBLOCK,
            Mode::from_bits_truncate(0o600),
        ) {
            Ok(fd) => {
                fchmod(&fd, Mode::from_raw_mode(0o600)).map_err(|_| TransportError::Io)?;
                File::from(fd)
            }
            Err(Errno::EXIST) => {
                let stat = statat(child_fd, TRANSPORT_LOCK, AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(|_| TransportError::Io)?;
                if !valid_lock_file(&stat, expected_uid) {
                    return Err(TransportError::LockUnsafe);
                }
                let fd = openat(
                    child_fd,
                    TRANSPORT_LOCK,
                    OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
                    Mode::empty(),
                )
                .map_err(|_| TransportError::Io)?;
                File::from(fd)
            }
            Err(_) => return Err(TransportError::Io),
        },
    };
    let opened = fstat(&file).map_err(|_| TransportError::Io)?;
    let path_stat = statat(child_fd, TRANSPORT_LOCK, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|_| TransportError::LockUnsafe)?;
    if !valid_lock_file(&opened, expected_uid)
        || !valid_lock_file(&path_stat, expected_uid)
        || !same_inode(&opened, &path_stat)
    {
        return Err(TransportError::LockUnsafe);
    }
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(file),
        Err(error) => {
            let error: io::Error = error.into();
            if error.kind() == io::ErrorKind::WouldBlock {
                Err(TransportError::Busy)
            } else {
                Err(TransportError::Io)
            }
        }
    }
}

enum SocketProbe {
    Active,
    Stale,
    Missing,
    Busy,
}

fn probe_socket(socket_path: &Path) -> Result<SocketProbe, TransportError> {
    let probe = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )
    .map_err(|_| TransportError::Io)?;
    let address = SocketAddrUnix::new(socket_path).map_err(|_| TransportError::Io)?;
    match unix_connect(&probe, &address) {
        Ok(()) => Ok(SocketProbe::Active),
        Err(Errno::CONNREFUSED) => Ok(SocketProbe::Stale),
        Err(Errno::NOENT) => Ok(SocketProbe::Missing),
        Err(_) => Ok(SocketProbe::Busy),
    }
}

fn prepare_socket_path(
    child_fd: &OwnedFd,
    socket_path: &Path,
    expected_uid: u32,
) -> Result<(), TransportError> {
    let stat = match statat(child_fd, TRANSPORT_SOCKET, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(()),
        Err(_) => return Err(TransportError::Io),
    };
    if !valid_socket(&stat, expected_uid) {
        return Err(TransportError::SocketUnsafe);
    }
    match probe_socket(socket_path)? {
        SocketProbe::Active | SocketProbe::Busy => Err(TransportError::Busy),
        SocketProbe::Missing => Ok(()),
        SocketProbe::Stale => {
            let again = statat(child_fd, TRANSPORT_SOCKET, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|_| TransportError::Io)?;
            if !valid_socket(&again, expected_uid) || !same_inode(&stat, &again) {
                return Err(TransportError::SocketUnsafe);
            }
            match unlinkat(child_fd, TRANSPORT_SOCKET, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => Ok(()),
                Err(_) => Err(TransportError::Io),
            }
        }
    }
}

struct TransportSocketGuard {
    child: OwnedFd,
    _node: OwnedFd,
    _lock: File,
    socket_dev: u64,
    socket_ino: u64,
    expected_uid: u32,
}

impl Drop for TransportSocketGuard {
    fn drop(&mut self) {
        let Ok(stat) = statat(&self.child, TRANSPORT_SOCKET, AtFlags::SYMLINK_NOFOLLOW) else {
            return;
        };
        if valid_socket_identity(&stat, self.expected_uid)
            && stat.st_dev == self.socket_dev
            && stat.st_ino == self.socket_ino
        {
            let _ = unlinkat(&self.child, TRANSPORT_SOCKET, AtFlags::empty());
        }
    }
}

fn bind_socket(store_dir: &Path) -> Result<(UnixListener, TransportSocketGuard), TransportError> {
    let expected_uid = geteuid().as_raw();
    let store_fd = open_store_dir(store_dir, expected_uid)?;
    let child = ensure_child_dir(&store_fd, expected_uid)?;
    drop(store_fd);
    let lock = open_lifetime_lock(&child, expected_uid)?;
    let socket_path = store_dir.join(TRANSPORT_DIR).join(TRANSPORT_SOCKET);
    prepare_socket_path(&child, &socket_path, expected_uid)?;
    let listener = StdUnixListener::bind(&socket_path).map_err(|error| match error.kind() {
        io::ErrorKind::AddrInUse => TransportError::Busy,
        io::ErrorKind::PermissionDenied => TransportError::SocketUnsafe,
        _ => TransportError::Io,
    })?;
    // На Linux fstat слушающего AF_UNIX-дескриптора не совпадает с inode
    // файлового узла, поэтому права и личность берутся у held O_PATH-узла.
    let node = openat(
        &child,
        TRANSPORT_SOCKET,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| TransportError::Io)?;
    let before = fstat(&node).map_err(|_| TransportError::Io)?;
    if !valid_socket_identity(&before, expected_uid) {
        return Err(TransportError::SocketUnsafe);
    }
    let path_before = statat(&child, TRANSPORT_SOCKET, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|_| TransportError::SocketUnsafe)?;
    if !valid_socket_identity(&path_before, expected_uid) || !same_inode(&before, &path_before) {
        return Err(TransportError::SocketUnsafe);
    }
    let guard = TransportSocketGuard {
        child,
        _node: node,
        _lock: lock,
        socket_dev: before.st_dev,
        socket_ino: before.st_ino,
        expected_uid,
    };
    let proc_path = format!("/proc/self/fd/{}", guard._node.as_raw_fd());
    chmod(proc_path, Mode::from_raw_mode(0o600)).map_err(|_| TransportError::Io)?;
    let after = fstat(&guard._node).map_err(|_| TransportError::Io)?;
    if !valid_socket(&after, expected_uid) || !same_inode(&before, &after) {
        return Err(TransportError::SocketUnsafe);
    }
    let path_after = statat(&guard.child, TRANSPORT_SOCKET, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|_| TransportError::SocketUnsafe)?;
    if !valid_socket(&path_after, expected_uid) || !same_inode(&before, &path_after) {
        return Err(TransportError::SocketUnsafe);
    }
    listener
        .set_nonblocking(true)
        .map_err(|_| TransportError::Io)?;
    let listener = UnixListener::from_std(listener).map_err(|_| TransportError::Io)?;
    Ok((listener, guard))
}

fn validate_client_layout(
    layout: &TransportLayout,
    expected_uid: u32,
) -> Result<(), TransportError> {
    let store_fd = open_store_dir(&layout.store_dir, expected_uid)?;
    let child = openat(
        &store_fd,
        TRANSPORT_DIR,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| match error {
        Errno::NOENT => TransportError::Unavailable,
        Errno::LOOP | Errno::NOTDIR => TransportError::DirUnsafe,
        _ => TransportError::Io,
    })?;
    let stat = fstat(&child).map_err(|_| TransportError::Io)?;
    if !valid_private_dir(&stat, expected_uid) {
        return Err(TransportError::DirUnsafe);
    }
    match statat(&child, TRANSPORT_SOCKET, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if valid_socket(&stat, expected_uid) => Ok(()),
        Ok(_) => Err(TransportError::SocketUnsafe),
        Err(Errno::NOENT) => Err(TransportError::Unavailable),
        Err(_) => Err(TransportError::Io),
    }
}

fn peer_uid(stream: &UnixStream) -> Option<u32> {
    stream.peer_cred().ok().map(|cred| cred.uid())
}

/// Строгая политика доверия: известный uid ядра обязан совпасть с эффективным uid.
pub fn peer_uid_matches(peer_uid: Option<u32>, expected_uid: u32) -> bool {
    peer_uid == Some(expected_uid)
}

pub struct MaintenanceTransportServer {
    coordinator: MaintenanceCoordinator,
    registry: Registry,
    listener: UnixListener,
    guard: TransportSocketGuard,
    #[cfg(feature = "testkit")]
    connection_finished: Option<tokio::sync::mpsc::UnboundedSender<()>>,
}

impl MaintenanceTransportServer {
    pub async fn bind(
        coordinator: MaintenanceCoordinator,
        registry: Registry,
        layout: TransportLayout,
    ) -> Result<Self, TransportError> {
        let store_dir = layout.store_dir;
        let (listener, guard) = tokio::task::spawn_blocking(move || bind_socket(&store_dir))
            .await
            .map_err(|_| TransportError::TaskFailed)??;
        Ok(Self {
            coordinator,
            registry,
            listener,
            guard,
            #[cfg(feature = "testkit")]
            connection_finished: None,
        })
    }

    #[cfg(feature = "testkit")]
    pub fn testkit_report_connection_finished(
        &mut self,
    ) -> tokio::sync::mpsc::UnboundedReceiver<()> {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        self.connection_finished = Some(sender);
        receiver
    }

    pub async fn serve(self, shutdown: CancellationToken) -> Result<(), TransportError> {
        let Self {
            coordinator,
            registry,
            listener,
            guard,
            #[cfg(feature = "testkit")]
            connection_finished,
        } = self;
        let semaphore = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let mut tasks: JoinSet<()> = JoinSet::new();
        let mut result = Ok(());
        'accept: loop {
            if shutdown.is_cancelled() {
                break;
            }
            let permit = tokio::select! {
                _ = shutdown.cancelled() => break,
                Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                    if joined.is_err() {
                        tracing::warn!(kind = "maintenance_transport_task_failed", "maintenance transport connection task failed");
                    }
                    continue;
                }
                permit = semaphore.clone().acquire_owned() => match permit {
                    Ok(permit) => permit,
                    Err(_) => break,
                },
            };
            let accepted = tokio::select! {
                _ = shutdown.cancelled() => {
                    drop(permit);
                    break;
                }
                Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                    if joined.is_err() {
                        tracing::warn!(kind = "maintenance_transport_task_failed", "maintenance transport connection task failed");
                    }
                    drop(permit);
                    continue;
                }
                accepted = listener.accept() => accepted,
            };
            match accepted {
                Ok((stream, _)) => {
                    if shutdown.is_cancelled() {
                        drop(stream);
                        drop(permit);
                        continue;
                    }
                    let coordinator = coordinator.clone();
                    let registry = registry.clone();
                    let shutdown = shutdown.clone();
                    #[cfg(feature = "testkit")]
                    let connection_finished = connection_finished.clone();
                    tasks.spawn(async move {
                        let _permit = permit;
                        if let Err(error) =
                            handle_connection(stream, coordinator, registry, shutdown).await
                        {
                            let code = error.code();
                            if matches!(
                                error,
                                TransportError::PeerRejected
                                    | TransportError::ProtocolInvalid
                                    | TransportError::ProtocolTooLarge
                            ) {
                                tracing::warn!(
                                    kind = "maintenance_transport_rejected",
                                    code,
                                    "maintenance transport connection rejected"
                                );
                            } else {
                                tracing::debug!(
                                    kind = "maintenance_transport_connection_ended",
                                    code,
                                    "maintenance transport connection ended"
                                );
                            }
                        }
                        #[cfg(feature = "testkit")]
                        if let Some(connection_finished) = connection_finished {
                            let _ = connection_finished.send(());
                        }
                    });
                }
                Err(_) => {
                    drop(permit);
                    result = Err(TransportError::Io);
                    break 'accept;
                }
            }
        }
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        drop(listener);
        drop(guard);
        result
    }
}

async fn write_response(
    stream: &mut UnixStream,
    response: &WireResponse,
    shutdown: &CancellationToken,
) -> Result<(), TransportError> {
    let bytes = serde_json::to_vec(response).map_err(|_| TransportError::ProtocolInvalid)?;
    if bytes.len() > MAX_RESPONSE_BYTES {
        return Err(TransportError::ProtocolTooLarge);
    }
    let write = async {
        stream.write_all(&bytes).await?;
        stream.shutdown().await?;
        Ok::<(), io::Error>(())
    };
    tokio::select! {
        _ = shutdown.cancelled() => Err(TransportError::Shutdown),
        finished = timeout(IO_TIMEOUT, write) => match finished {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) | Err(_) => Err(TransportError::Io),
        },
    }
}

async fn write_error(
    stream: &mut UnixStream,
    request_id: Uuid,
    code: &str,
    kind: ErrorKind,
    shutdown: &CancellationToken,
) -> Result<(), TransportError> {
    let response = WireResponse {
        version: PROTOCOL_VERSION,
        request_id,
        ok: false,
        result: None,
        error: Some(WireError {
            kind,
            code: code.to_owned(),
        }),
    };
    write_response(stream, &response, shutdown).await
}

async fn handle_connection(
    mut stream: UnixStream,
    coordinator: MaintenanceCoordinator,
    registry: Registry,
    shutdown: CancellationToken,
) -> Result<(), TransportError> {
    let expected_uid = geteuid().as_raw();
    if !peer_uid_matches(peer_uid(&stream), expected_uid) {
        return Err(TransportError::PeerRejected);
    }
    let bytes = tokio::select! {
        _ = shutdown.cancelled() => return Err(TransportError::Shutdown),
        frame = read_frame(&mut stream, MAX_REQUEST_BYTES) => match frame {
            Ok(bytes) => bytes,
            Err(FrameError::TooLarge) => return Err(TransportError::ProtocolTooLarge),
            Err(_) => return Err(TransportError::Io),
        },
    };
    let wire = match parse_request_bytes(&bytes) {
        Ok(wire) => wire,
        Err(()) => return Err(TransportError::ProtocolInvalid),
    };
    if wire.request_id.is_nil() {
        return Err(TransportError::ProtocolInvalid);
    }
    let request_id = wire.request_id;
    let validated = match validate_request(&wire) {
        Ok(validated) => validated,
        Err(error) => {
            return write_error(
                &mut stream,
                request_id,
                error.code,
                ErrorKind::Refused,
                &shutdown,
            )
            .await;
        }
    };
    if registry.is_shutting_down() || shutdown.is_cancelled() {
        return write_error(
            &mut stream,
            request_id,
            TransportError::Shutdown.code(),
            ErrorKind::Refused,
            &shutdown,
        )
        .await;
    }
    let executed = tokio::select! {
        _ = shutdown.cancelled() => return Err(TransportError::Shutdown),
        result = timeout(COMMAND_TIMEOUT, execute_command(&coordinator, &validated)) => result,
    };
    let response = match executed {
        Ok(Ok(result)) => WireResponse {
            version: PROTOCOL_VERSION,
            request_id,
            ok: true,
            result: Some(result),
            error: None,
        },
        Ok(Err(error)) => WireResponse {
            version: PROTOCOL_VERSION,
            request_id,
            ok: false,
            result: None,
            error: Some(WireError {
                kind: error_kind(error.code()).unwrap_or(ErrorKind::Uncertain),
                code: error.code().to_owned(),
            }),
        },
        Err(_) => WireResponse {
            version: PROTOCOL_VERSION,
            request_id,
            ok: false,
            result: None,
            error: Some(WireError {
                kind: ErrorKind::Uncertain,
                code: "transport_command_timeout".to_owned(),
            }),
        },
    };
    write_response(&mut stream, &response, &shutdown).await
}

fn owner_of(request: &OperationRequest) -> MaintenanceOwner {
    MaintenanceOwner {
        installation_id: request.installation_id,
        operation_id: request.operation_id,
        round: request.round,
        coordinator_id: request.coordinator_id,
        coordinator_generation: request.coordinator_generation,
        carrier_id: request.carrier_id,
    }
}

async fn execute_command(
    coordinator: &MaintenanceCoordinator,
    request: &ValidatedRequest,
) -> Result<WireResult, CoordinatorError> {
    match request.command {
        WireCommand::Status => {
            let status = coordinator.status().await?;
            let active = status.active.map(
                |CoordinatorActive {
                     binding,
                     phase,
                     attempt_id,
                 }| WireActive {
                    binding,
                    phase: WirePhase::from(phase),
                    attempt_id,
                },
            );
            Ok(WireResult::Status(Box::new(WireStatus {
                installation_id: status.installation_id,
                restore_generation: status.restore_generation,
                maximum_round: status.maximum_round,
                active,
                last_aborted: status.last_aborted,
                last_reconciled: status.last_reconciled,
            })))
        }
        WireCommand::Open => {
            let operation = request
                .operation
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            let opened = coordinator.open(operation).await?;
            Ok(WireResult::Opened(Box::new(WireOpened {
                binding: opened.binding,
                phase: WirePhase::from(opened.phase),
                attempt_id: opened.attempt_id,
                replayed: opened.replayed,
            })))
        }
        WireCommand::PreparePbsSnapshot => {
            let operation = request
                .operation
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            let result = match coordinator.prepare_pbs_snapshot(operation).await? {
                PreparePbsOutcome::Prepared(attempt) => {
                    WireResult::Prepared(Box::new(WirePrepared {
                        attempt: WireSnapshotAttempt::from(*attempt),
                    }))
                }
                PreparePbsOutcome::Pending { attempt_id } => {
                    WireResult::Pending(Box::new(WirePending { attempt_id }))
                }
                PreparePbsOutcome::Waiting { blockers } => {
                    WireResult::Waiting(Box::new(WireWaiting {
                        blockers: blockers.into_iter().map(WireBlocker::from).collect(),
                    }))
                }
            };
            Ok(result)
        }
        WireCommand::RecordPbsReceipt => {
            let operation = request
                .operation
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            let attempt = request
                .expected_attempt
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            let receipt = request
                .receipt
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            let pinned = coordinator
                .record_pbs_receipt(operation, attempt, receipt)
                .await?;
            Ok(WireResult::Pinned(Box::new(WirePinned {
                pin: WirePinnedSnapshot::from(pinned),
            })))
        }
        WireCommand::VerifyPbsContinuity => {
            let operation = request
                .operation
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            let pin = request
                .expected_pin
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            coordinator.verify_pbs_continuity(operation, pin).await?;
            Ok(WireResult::Verified(Box::new(WireVerified {
                binding: pin.binding.clone(),
                attempt_id: pin.attempt_id,
            })))
        }
        WireCommand::DispatchHandoff => {
            let operation = request
                .operation
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            let pin = request
                .expected_pin
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            let decision = coordinator.dispatch_handoff(operation, pin).await?;
            let expected_owner = owner_of(operation);
            let matches = decision.owner() == &expected_owner
                && decision.restore_generation() == operation.restore_generation
                && job_quiet::scope_digest_hex(decision.scope_digest()) == pin.binding.scope_digest;
            drop(decision);
            if !matches {
                return Err(CoordinatorError::InvalidState);
            }
            Ok(WireResult::Dispatched(Box::new(WireDispatched {
                binding: pin.binding.clone(),
                attempt_id: pin.attempt_id,
            })))
        }
        WireCommand::Abort => {
            let operation = request
                .operation
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            let aborted = coordinator.abort(operation).await?;
            Ok(WireResult::Aborted(Box::new(WireAborted {
                binding: aborted.binding,
                released: aborted.released,
                blockers: aborted
                    .blockers
                    .into_iter()
                    .map(WireBlocker::from)
                    .collect(),
            })))
        }
        WireCommand::ReleaseAfterAbort => {
            let operation = request
                .operation
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            let released = coordinator.release_after_abort(operation).await?;
            Ok(WireResult::ReleaseResult(Box::new(WireReleaseResult {
                released: released.released,
                blockers: released
                    .blockers
                    .into_iter()
                    .map(WireBlocker::from)
                    .collect(),
            })))
        }
        WireCommand::ReconcileHandoff => {
            let operation = request
                .operation
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            let pin = request
                .expected_pin
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            let evidence = request
                .reconcile
                .as_ref()
                .ok_or(CoordinatorError::InvalidState)?;
            let reconciled = coordinator
                .reconcile_handoff(operation, pin, evidence)
                .await?;
            Ok(WireResult::Reconciled(Box::new(WireReconcileResult {
                outcome: reconciled.outcome,
                released: reconciled.released,
                blockers: reconciled
                    .blockers
                    .into_iter()
                    .map(WireBlocker::from)
                    .collect(),
            })))
        }
    }
}

fn binding_shape(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.get("target").is_some_and(Value::is_object)
        && object
            .get("members")
            .and_then(Value::as_array)
            .is_some_and(|members| members.iter().all(Value::is_object))
}

fn receipt_shape(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.get("identity").is_some_and(Value::is_object)
}

fn validate_request_shape(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if let Some(operation) = object.get("operation") {
        let Some(operation) = operation.as_object() else {
            return false;
        };
        if !operation.get("target").is_some_and(Value::is_object) {
            return false;
        }
    }
    if let Some(attempt) = object.get("expected_attempt") {
        let Some(attempt) = attempt.as_object() else {
            return false;
        };
        if !attempt.get("binding").is_some_and(binding_shape) {
            return false;
        }
    }
    if let Some(receipt) = object.get("receipt")
        && !receipt_shape(receipt)
    {
        return false;
    }
    if let Some(pin) = object.get("expected_pin") {
        let Some(pin) = pin.as_object() else {
            return false;
        };
        if !pin.get("binding").is_some_and(binding_shape)
            || !pin.get("receipt").is_some_and(receipt_shape)
        {
            return false;
        }
    }
    if let Some(reconcile) = object.get("reconcile") {
        let Some(reconcile) = reconcile.as_object() else {
            return false;
        };
        if !reconcile.get("outcome").is_some_and(Value::is_string) {
            return false;
        }
        if let Some(rollback) = reconcile.get("rollback")
            && !rollback.is_object()
        {
            return false;
        }
    }
    true
}

fn validate_response_shape(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if let Some(error) = object.get("error")
        && !error.is_object()
    {
        return false;
    }
    let Some(result) = object.get("result") else {
        return true;
    };
    let Some(result) = result.as_object() else {
        return false;
    };
    let Some(payload) = result.get("payload").and_then(Value::as_object) else {
        return false;
    };
    match result.get("outcome").and_then(Value::as_str) {
        Some("status") => {
            if !payload.contains_key("active") || !payload.contains_key("last_aborted") {
                return false;
            }
            if let Some(active) = payload.get("active")
                && !active.is_null()
            {
                let Some(active) = active.as_object() else {
                    return false;
                };
                if !active.contains_key("attempt_id")
                    || !active.get("binding").is_some_and(binding_shape)
                {
                    return false;
                }
            }
            if let Some(last) = payload.get("last_aborted")
                && !last.is_null()
                && !binding_shape(last)
            {
                return false;
            }
        }
        Some("opened") => {
            if !payload.contains_key("attempt_id")
                || !payload.get("binding").is_some_and(binding_shape)
            {
                return false;
            }
        }
        Some("prepared") => {
            let Some(attempt) = payload.get("attempt").and_then(Value::as_object) else {
                return false;
            };
            if !attempt.get("binding").is_some_and(binding_shape) {
                return false;
            }
        }
        Some("pinned") => {
            let Some(pin) = payload.get("pin").and_then(Value::as_object) else {
                return false;
            };
            if !pin.get("binding").is_some_and(binding_shape)
                || !pin.get("receipt").is_some_and(receipt_shape)
            {
                return false;
            }
        }
        Some("verified" | "dispatched" | "aborted") => {
            if !payload.get("binding").is_some_and(binding_shape) {
                return false;
            }
        }
        Some("pending" | "waiting" | "release_result") => {}
        Some("reconciled") => {
            if !payload.get("outcome").is_some_and(Value::is_string)
                || !payload.get("released").is_some_and(Value::is_boolean)
                || !payload
                    .get("blockers")
                    .and_then(Value::as_array)
                    .is_some_and(|items| items.len() <= 32)
            {
                return false;
            }
        }
        _ => return false,
    }
    true
}

fn parse_request_bytes(bytes: &[u8]) -> Result<WireRequest, ()> {
    let wire: WireRequest = serde_json::from_slice(bytes).map_err(|_| ())?;
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ())?;
    if !validate_request_shape(&value) {
        return Err(());
    }
    Ok(wire)
}

fn parse_response_bytes(bytes: &[u8]) -> Result<WireResponse, ()> {
    let reply: WireResponse = serde_json::from_slice(bytes).map_err(|_| ())?;
    let value: Value = serde_json::from_slice(bytes).map_err(|_| ())?;
    if !validate_response_shape(&value) {
        return Err(());
    }
    Ok(reply)
}

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRequest {
    version: u32,
    request_id: Uuid,
    command: String,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    operation: Option<WireOperationRequest>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    expected_attempt: Option<WireSnapshotAttempt>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    receipt: Option<PbsSnapshotReceipt>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    expected_pin: Option<WirePinnedSnapshot>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    reconcile: Option<WireReconcile>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireReconcile {
    outcome: TerminalOutcome,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    rollback: Option<RollbackEvidence>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireOperationRequest {
    installation_id: Uuid,
    restore_generation: Uuid,
    operation_id: Uuid,
    round: i64,
    coordinator_id: Uuid,
    coordinator_generation: Uuid,
    carrier_id: Uuid,
    target: DeploymentTarget,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireSnapshotAttempt {
    attempt_id: Uuid,
    binding: OperationBinding,
    issued_unix: i64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WirePinnedSnapshot {
    binding: OperationBinding,
    attempt_id: Uuid,
    issued_unix: i64,
    receipt: PbsSnapshotReceipt,
}

impl From<SnapshotAttempt> for WireSnapshotAttempt {
    fn from(attempt: SnapshotAttempt) -> Self {
        Self {
            attempt_id: attempt.attempt_id,
            binding: attempt.binding,
            issued_unix: attempt.issued_unix,
        }
    }
}

impl From<PinnedSnapshot> for WirePinnedSnapshot {
    fn from(pin: PinnedSnapshot) -> Self {
        Self {
            binding: pin.binding,
            attempt_id: pin.attempt_id,
            issued_unix: pin.issued_unix,
            receipt: pin.receipt,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireResponse {
    version: u32,
    request_id: Uuid,
    ok: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    result: Option<WireResult>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    error: Option<WireError>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireError {
    kind: ErrorKind,
    code: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ErrorKind {
    Refused,
    Uncertain,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(
    tag = "outcome",
    content = "payload",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum WireResult {
    Status(Box<WireStatus>),
    Opened(Box<WireOpened>),
    Prepared(Box<WirePrepared>),
    Pending(Box<WirePending>),
    Waiting(Box<WireWaiting>),
    Pinned(Box<WirePinned>),
    Verified(Box<WireVerified>),
    Dispatched(Box<WireDispatched>),
    Aborted(Box<WireAborted>),
    ReleaseResult(Box<WireReleaseResult>),
    Reconciled(Box<WireReconcileResult>),
}

impl WireResult {
    fn command(&self) -> WireCommand {
        match self {
            Self::Status(_) => WireCommand::Status,
            Self::Opened(_) => WireCommand::Open,
            Self::Prepared(_) | Self::Pending(_) | Self::Waiting(_) => {
                WireCommand::PreparePbsSnapshot
            }
            Self::Pinned(_) => WireCommand::RecordPbsReceipt,
            Self::Verified(_) => WireCommand::VerifyPbsContinuity,
            Self::Dispatched(_) => WireCommand::DispatchHandoff,
            Self::Aborted(_) => WireCommand::Abort,
            Self::ReleaseResult(_) => WireCommand::ReleaseAfterAbort,
            Self::Reconciled(_) => WireCommand::ReconcileHandoff,
        }
    }

    fn is_waiting(&self) -> bool {
        matches!(self, Self::Waiting(_))
            || matches!(self, Self::Aborted(aborted) if !aborted.released)
            || matches!(self, Self::ReleaseResult(released) if !released.released)
            || matches!(self, Self::Reconciled(reconciled) if !reconciled.released)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireStatus {
    installation_id: Uuid,
    restore_generation: Uuid,
    maximum_round: i64,
    active: Option<WireActive>,
    last_aborted: Option<OperationBinding>,
    #[serde(
        default,
        deserialize_with = "deserialize_present",
        skip_serializing_if = "Option::is_none"
    )]
    last_reconciled: Option<ReconciledRecord>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireActive {
    binding: OperationBinding,
    phase: WirePhase,
    attempt_id: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WirePhase {
    Bound,
    PbsPending,
    PbsVerified,
    HandoffIntent,
}

impl From<ExternalPhase> for WirePhase {
    fn from(phase: ExternalPhase) -> Self {
        match phase {
            ExternalPhase::Bound => Self::Bound,
            ExternalPhase::PbsPending => Self::PbsPending,
            ExternalPhase::PbsVerified => Self::PbsVerified,
            ExternalPhase::HandoffIntent => Self::HandoffIntent,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireOpened {
    binding: OperationBinding,
    phase: WirePhase,
    attempt_id: Option<Uuid>,
    replayed: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WirePrepared {
    attempt: WireSnapshotAttempt,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WirePending {
    attempt_id: Uuid,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireWaiting {
    blockers: Vec<WireBlocker>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WirePinned {
    pin: WirePinnedSnapshot,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireVerified {
    binding: OperationBinding,
    attempt_id: Uuid,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireDispatched {
    binding: OperationBinding,
    attempt_id: Uuid,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireAborted {
    binding: OperationBinding,
    released: bool,
    blockers: Vec<WireBlocker>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireReleaseResult {
    released: bool,
    blockers: Vec<WireBlocker>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireReconcileResult {
    outcome: TerminalOutcome,
    released: bool,
    blockers: Vec<WireBlocker>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireBlocker {
    #[serde(rename = "coordinator_pending_start_parked")]
    PendingStartParked,
    #[serde(rename = "coordinator_pending_starts")]
    PendingStarts,
    #[serde(rename = "coordinator_unresolved_attempts")]
    UnresolvedAttempts,
    #[serde(rename = "coordinator_missing_session")]
    MissingSession,
    #[serde(rename = "coordinator_missing_capability")]
    MissingCapability,
    #[serde(rename = "coordinator_missing_announcement")]
    MissingAnnouncement,
    #[serde(rename = "coordinator_request_failed")]
    RequestFailed,
    #[serde(rename = "coordinator_worker_reply_rejected")]
    WorkerReplyRejected,
    #[serde(rename = "coordinator_worker_not_quiet")]
    WorkerNotQuiet,
    #[serde(rename = "coordinator_generation_mismatch")]
    GenerationMismatch,
    #[serde(rename = "coordinator_journal_not_committed")]
    JournalNotCommitted,
    #[serde(rename = "coordinator_journal_stopped")]
    JournalStopped,
    #[serde(rename = "coordinator_journal_invalid")]
    JournalInvalid,
    #[serde(rename = "coordinator_journal_not_current")]
    JournalNotCurrent,
    #[serde(rename = "coordinator_evidence_changed")]
    EvidenceChanged,
    #[serde(rename = "coordinator_scope_changed")]
    ScopeChanged,
    #[serde(rename = "coordinator_fence_not_held")]
    FenceNotHeld,
    #[serde(rename = "coordinator_handoff_unknown")]
    HandoffUnknown,
    #[serde(rename = "coordinator_handoff_not_unknown")]
    HandoffNotUnknown,
    #[serde(rename = "coordinator_not_aborted")]
    NotAborted,
    #[serde(rename = "coordinator_no_active_fence")]
    NoActiveFence,
    #[serde(rename = "coordinator_quiet_not_ready")]
    QuietNotReady,
    #[serde(rename = "coordinator_worker_version_mismatch")]
    WorkerVersionMismatch,
}

impl From<CoordinatorBlocker> for WireBlocker {
    fn from(blocker: CoordinatorBlocker) -> Self {
        match blocker {
            CoordinatorBlocker::PendingStartParked => Self::PendingStartParked,
            CoordinatorBlocker::PendingStarts => Self::PendingStarts,
            CoordinatorBlocker::UnresolvedAttempts => Self::UnresolvedAttempts,
            CoordinatorBlocker::MissingSession => Self::MissingSession,
            CoordinatorBlocker::MissingCapability => Self::MissingCapability,
            CoordinatorBlocker::MissingAnnouncement => Self::MissingAnnouncement,
            CoordinatorBlocker::RequestFailed => Self::RequestFailed,
            CoordinatorBlocker::WorkerReplyRejected => Self::WorkerReplyRejected,
            CoordinatorBlocker::WorkerNotQuiet => Self::WorkerNotQuiet,
            CoordinatorBlocker::GenerationMismatch => Self::GenerationMismatch,
            CoordinatorBlocker::JournalNotCommitted => Self::JournalNotCommitted,
            CoordinatorBlocker::JournalStopped => Self::JournalStopped,
            CoordinatorBlocker::JournalInvalid => Self::JournalInvalid,
            CoordinatorBlocker::JournalNotCurrent => Self::JournalNotCurrent,
            CoordinatorBlocker::EvidenceChanged => Self::EvidenceChanged,
            CoordinatorBlocker::ScopeChanged => Self::ScopeChanged,
            CoordinatorBlocker::FenceNotHeld => Self::FenceNotHeld,
            CoordinatorBlocker::HandoffUnknown => Self::HandoffUnknown,
            CoordinatorBlocker::HandoffNotUnknown => Self::HandoffNotUnknown,
            CoordinatorBlocker::NotAborted => Self::NotAborted,
            CoordinatorBlocker::NoActiveFence => Self::NoActiveFence,
            CoordinatorBlocker::QuietNotReady => Self::QuietNotReady,
            CoordinatorBlocker::WorkerVersionMismatch => Self::WorkerVersionMismatch,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WireCommand {
    Status,
    Open,
    PreparePbsSnapshot,
    RecordPbsReceipt,
    VerifyPbsContinuity,
    DispatchHandoff,
    Abort,
    ReleaseAfterAbort,
    ReconcileHandoff,
}

impl WireCommand {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "status" => Some(Self::Status),
            "open" => Some(Self::Open),
            "prepare_pbs_snapshot" => Some(Self::PreparePbsSnapshot),
            "record_pbs_receipt" => Some(Self::RecordPbsReceipt),
            "verify_pbs_continuity" => Some(Self::VerifyPbsContinuity),
            "dispatch_handoff" => Some(Self::DispatchHandoff),
            "abort" => Some(Self::Abort),
            "release_after_abort" => Some(Self::ReleaseAfterAbort),
            "reconcile_handoff" => Some(Self::ReconcileHandoff),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
struct ProtocolError {
    code: &'static str,
}

impl ProtocolError {
    const fn new(code: &'static str) -> Self {
        Self { code }
    }
}

struct ValidatedRequest {
    request_id: Uuid,
    command: WireCommand,
    operation: Option<OperationRequest>,
    expected_attempt: Option<SnapshotAttempt>,
    receipt: Option<PbsSnapshotReceipt>,
    expected_pin: Option<PinnedSnapshot>,
    reconcile: Option<ReconciliationEvidence>,
}

fn invalid_shape() -> ProtocolError {
    ProtocolError::new("protocol_invalid_request")
}

fn operation_from_wire(wire: &WireOperationRequest) -> Result<OperationRequest, ProtocolError> {
    let request = OperationRequest {
        installation_id: wire.installation_id,
        restore_generation: wire.restore_generation,
        operation_id: wire.operation_id,
        round: wire.round,
        coordinator_id: wire.coordinator_id,
        coordinator_generation: wire.coordinator_generation,
        carrier_id: wire.carrier_id,
        target: wire.target.clone(),
    };
    if request.installation_id.is_nil()
        || request.restore_generation.is_nil()
        || request.operation_id.is_nil()
        || request.round <= 0
        || request.coordinator_id.is_nil()
        || request.coordinator_generation.is_nil()
        || request.carrier_id.is_nil()
    {
        return Err(invalid_shape());
    }
    validate_target(&request.target).map_err(|_| invalid_shape())?;
    Ok(request)
}

fn attempt_from_wire(wire: &WireSnapshotAttempt) -> Result<SnapshotAttempt, ProtocolError> {
    if wire.attempt_id.is_nil() || wire.issued_unix <= 0 || wire.issued_unix > 9_999_999_999 {
        return Err(invalid_shape());
    }
    validate_binding(&wire.binding).map_err(|_| invalid_shape())?;
    Ok(SnapshotAttempt {
        attempt_id: wire.attempt_id,
        binding: wire.binding.clone(),
        issued_unix: wire.issued_unix,
    })
}

fn pin_from_wire(wire: &WirePinnedSnapshot) -> Result<PinnedSnapshot, ProtocolError> {
    if wire.attempt_id.is_nil() || wire.issued_unix <= 0 || wire.issued_unix > 9_999_999_999 {
        return Err(invalid_shape());
    }
    validate_binding(&wire.binding).map_err(|_| invalid_shape())?;
    check_receipt_for_attempt(
        &wire.receipt,
        &wire.binding,
        wire.attempt_id,
        wire.issued_unix,
    )
    .map_err(|_| invalid_shape())?;
    Ok(PinnedSnapshot {
        binding: wire.binding.clone(),
        attempt_id: wire.attempt_id,
        issued_unix: wire.issued_unix,
        receipt: wire.receipt.clone(),
    })
}

fn validate_request(wire: &WireRequest) -> Result<ValidatedRequest, ProtocolError> {
    if wire.version != PROTOCOL_VERSION {
        return Err(ProtocolError::new("protocol_unsupported_version"));
    }
    if wire.request_id.is_nil() {
        return Err(invalid_shape());
    }
    let command = WireCommand::parse(&wire.command)
        .ok_or_else(|| ProtocolError::new("protocol_unknown_command"))?;
    let uses_operation = matches!(
        command,
        WireCommand::Open
            | WireCommand::PreparePbsSnapshot
            | WireCommand::RecordPbsReceipt
            | WireCommand::VerifyPbsContinuity
            | WireCommand::DispatchHandoff
            | WireCommand::Abort
            | WireCommand::ReleaseAfterAbort
            | WireCommand::ReconcileHandoff
    );
    let uses_attempt = command == WireCommand::RecordPbsReceipt;
    let uses_receipt = command == WireCommand::RecordPbsReceipt;
    let uses_pin = matches!(
        command,
        WireCommand::VerifyPbsContinuity
            | WireCommand::DispatchHandoff
            | WireCommand::ReconcileHandoff
    );
    let uses_reconcile = command == WireCommand::ReconcileHandoff;
    let check_field = |present: bool, required: bool| -> Result<(), ProtocolError> {
        match (required, present) {
            (true, true) | (false, false) => Ok(()),
            (true, false) => Err(invalid_shape()),
            (false, true) => Err(ProtocolError::new("protocol_unexpected_field")),
        }
    };
    check_field(wire.operation.is_some(), uses_operation)?;
    check_field(wire.expected_attempt.is_some(), uses_attempt)?;
    check_field(wire.receipt.is_some(), uses_receipt)?;
    check_field(wire.expected_pin.is_some(), uses_pin)?;
    check_field(wire.reconcile.is_some(), uses_reconcile)?;

    let operation = match &wire.operation {
        Some(operation) => Some(operation_from_wire(operation)?),
        None => None,
    };
    let expected_attempt = match &wire.expected_attempt {
        Some(attempt) => Some(attempt_from_wire(attempt)?),
        None => None,
    };
    let receipt = wire.receipt.clone();
    if command == WireCommand::RecordPbsReceipt {
        let attempt = expected_attempt.as_ref().ok_or_else(invalid_shape)?;
        let receipt = receipt.as_ref().ok_or_else(invalid_shape)?;
        if receipt.attempt_id != attempt.attempt_id {
            return Err(invalid_shape());
        }
        check_receipt_for_attempt(
            receipt,
            &attempt.binding,
            attempt.attempt_id,
            attempt.issued_unix,
        )
        .map_err(|_| invalid_shape())?;
    }
    let expected_pin = match &wire.expected_pin {
        Some(pin) => Some(pin_from_wire(pin)?),
        None => None,
    };
    let reconcile = match &wire.reconcile {
        Some(reconcile) => {
            let evidence = match reconcile.outcome {
                TerminalOutcome::Updated => {
                    if reconcile.rollback.is_some() {
                        return Err(invalid_shape());
                    }
                    ReconciliationEvidence::Updated
                }
                TerminalOutcome::RolledBack => {
                    let rollback = reconcile.rollback.clone().ok_or_else(invalid_shape)?;
                    if rollback.record_id.is_nil()
                        || rollback.database_oid == 0
                        || rollback.record_result != "RolledBack"
                        || rollback.record_phase != "done"
                    {
                        return Err(invalid_shape());
                    }
                    ReconciliationEvidence::RolledBack(rollback)
                }
            };
            Some(evidence)
        }
        None => None,
    };
    if let (Some(operation), Some(attempt)) = (&operation, &expected_attempt)
        && !binding_matches_request(&attempt.binding, operation)
    {
        return Err(invalid_shape());
    }
    if let (Some(operation), Some(pin)) = (&operation, &expected_pin)
        && !binding_matches_request(&pin.binding, operation)
    {
        return Err(invalid_shape());
    }
    Ok(ValidatedRequest {
        request_id: wire.request_id,
        command,
        operation,
        expected_attempt,
        receipt,
        expected_pin,
        reconcile,
    })
}

const UNCERTAIN_ERROR_CODES: &[&str] = &[
    "transport_command_timeout",
    "transport_io",
    "transport_task_failed",
    "coordinator_handoff_post_commit_invalidated",
    "coordinator_invalid_state",
    "coordinator_store_contradiction",
    "coordinator_store_corrupt",
    "coordinator_store_io",
    "coordinator_store_task_failed",
    "maintenance_database",
    "maintenance_startup_layout_invalid",
    "maintenance_startup_store_unsafe",
    "maintenance_startup_store_io",
    "maintenance_startup_record_busy",
    "maintenance_startup_record_corrupt",
    "maintenance_startup_record_missing",
    "maintenance_startup_record_orphan",
    "maintenance_startup_db_error",
    "maintenance_startup_installation_mismatch",
    "maintenance_startup_restore_generation_mismatch",
    "maintenance_startup_installation_owner_mismatch",
    "maintenance_startup_held_fence_conflict",
    "maintenance_startup_owner_mismatch",
    "maintenance_startup_round_mismatch",
    "maintenance_startup_record_superseded",
    "maintenance_startup_membership_mismatch",
    "maintenance_startup_scope_mismatch",
    "maintenance_startup_history_mismatch",
    "maintenance_startup_state_mismatch",
    "maintenance_startup_intent_held_none",
];

const REFUSED_ERROR_CODES: &[&str] = &[
    "protocol_unsupported_version",
    "protocol_unknown_command",
    "protocol_unexpected_field",
    "protocol_invalid_request",
    "transport_unsupported_deployment",
    "transport_layout_invalid",
    "transport_store_unsafe",
    "transport_dir_unsafe",
    "transport_lock_unsafe",
    "transport_socket_unsafe",
    "transport_busy",
    "transport_unavailable",
    "transport_peer_rejected",
    "transport_protocol_invalid",
    "transport_protocol_too_large",
    "transport_shutting_down",
    "coordinator_invalid_input",
    "coordinator_unsupported_deployment",
    "coordinator_identity_mismatch",
    "coordinator_restore_generation_mismatch",
    "coordinator_target_mismatch",
    "coordinator_binding_mismatch",
    "coordinator_round_not_newer",
    "coordinator_release_not_matched",
    "coordinator_no_active_operation",
    "coordinator_already_verified",
    "coordinator_handoff_intent_recorded",
    "coordinator_pending_attempt",
    "coordinator_not_owner",
    "coordinator_store_missing",
    "coordinator_store_busy",
    "coordinator_store_unsafe",
    "coordinator_quiet_blocked",
    "coordinator_handoff_stale_proof",
    "coordinator_handoff_blocked",
    "coordinator_handoff_already_consumed",
    "coordinator_receipt_rejected",
    "coordinator_reconcile_not_allowed",
    "coordinator_reconcile_conflict",
    "coordinator_outcome_mismatch",
    "maintenance_invalid_request",
    "maintenance_installation_mismatch",
    "maintenance_coordinator_conflict",
    "maintenance_stale_round",
    "maintenance_not_reconcilable",
    "maintenance_reconcile_conflict",
    "maintenance_already_reconciled",
    "maintenance_unresolved_work",
    "maintenance_not_owner",
    "maintenance_scope_mismatch",
    "maintenance_generation_changed",
    "maintenance_membership_changed",
    "maintenance_active_hold",
    "maintenance_handoff_unknown",
    "maintenance_carrier_not_carrier",
    "maintenance_carrier_not_found",
    "maintenance_not_found",
    "maintenance_not_withdrawable",
    "maintenance_withdrawal_conflict",
];

fn error_kind(code: &str) -> Option<ErrorKind> {
    if UNCERTAIN_ERROR_CODES.contains(&code) {
        Some(ErrorKind::Uncertain)
    } else if REFUSED_ERROR_CODES.contains(&code) {
        Some(ErrorKind::Refused)
    } else {
        None
    }
}

fn binding_matches_request(binding: &OperationBinding, request: &OperationRequest) -> bool {
    binding.installation_id == request.installation_id
        && binding.restore_generation == request.restore_generation
        && binding.operation_id == request.operation_id
        && binding.round == request.round
        && binding.coordinator_id == request.coordinator_id
        && binding.coordinator_generation == request.coordinator_generation
        && binding.carrier_id == request.carrier_id
        && binding.target == request.target
}

fn validate_result(result: &WireResult, request: &ValidatedRequest) -> Result<(), ()> {
    match result {
        WireResult::Status(status) => {
            if status.installation_id.is_nil()
                || status.restore_generation.is_nil()
                || status.maximum_round < 0
            {
                return Err(());
            }
            if let Some(active) = &status.active {
                validate_binding(&active.binding).map_err(|_| ())?;
                if active.binding.installation_id != status.installation_id
                    || active.binding.restore_generation != status.restore_generation
                    || active.binding.round != status.maximum_round
                {
                    return Err(());
                }
                match active.phase {
                    WirePhase::Bound => {
                        if active.attempt_id.is_some() {
                            return Err(());
                        }
                    }
                    WirePhase::PbsPending | WirePhase::PbsVerified | WirePhase::HandoffIntent => {
                        if active.attempt_id.is_none_or(|id| id.is_nil()) {
                            return Err(());
                        }
                    }
                }
            }
            let mut history_max = 0i64;
            if let Some(last) = &status.last_aborted {
                validate_binding(last).map_err(|_| ())?;
                if last.installation_id != status.installation_id
                    || last.restore_generation != status.restore_generation
                {
                    return Err(());
                }
                history_max = history_max.max(last.round);
                if let Some(active) = &status.active
                    && last.round >= active.binding.round
                {
                    return Err(());
                }
            }
            if let Some(last) = &status.last_reconciled {
                validate_reconciled(last, status.installation_id).map_err(|_| ())?;
                if last.binding.installation_id != status.installation_id
                    || last.binding.restore_generation != status.restore_generation
                {
                    return Err(());
                }
                history_max = history_max.max(last.binding.round);
                if let Some(active) = &status.active
                    && last.binding.round >= active.binding.round
                {
                    return Err(());
                }
            }
            if status.active.is_none()
                && status.last_aborted.is_none()
                && status.last_reconciled.is_none()
                && status.maximum_round != 0
            {
                return Err(());
            }
            if status.active.is_none()
                && (status.last_aborted.is_some() || status.last_reconciled.is_some())
                && status.maximum_round != history_max
            {
                return Err(());
            }
        }
        WireResult::Opened(opened) => {
            validate_binding(&opened.binding).map_err(|_| ())?;
            let operation = request.operation.as_ref().ok_or(())?;
            if !binding_matches_request(&opened.binding, operation) {
                return Err(());
            }
            if !opened.replayed && (opened.phase != WirePhase::Bound || opened.attempt_id.is_some())
            {
                return Err(());
            }
            match opened.phase {
                WirePhase::Bound => {
                    if opened.attempt_id.is_some() {
                        return Err(());
                    }
                }
                WirePhase::PbsPending | WirePhase::PbsVerified | WirePhase::HandoffIntent => {
                    if opened.attempt_id.is_none_or(|id| id.is_nil()) {
                        return Err(());
                    }
                }
            }
        }
        WireResult::Prepared(prepared) => {
            let attempt = attempt_from_wire(&prepared.attempt).map_err(|_| ())?;
            let operation = request.operation.as_ref().ok_or(())?;
            if !binding_matches_request(&attempt.binding, operation) {
                return Err(());
            }
        }
        WireResult::Pending(pending) => {
            if pending.attempt_id.is_nil() {
                return Err(());
            }
        }
        WireResult::Waiting(waiting) => {
            if waiting.blockers.is_empty() || waiting.blockers.len() > 32 {
                return Err(());
            }
        }
        WireResult::Pinned(pinned) => {
            validate_pinned_response(&pinned.pin)?;
            let operation = request.operation.as_ref().ok_or(())?;
            let expected_attempt = request.expected_attempt.as_ref().ok_or(())?;
            let expected_receipt = request.receipt.as_ref().ok_or(())?;
            if !binding_matches_request(&pinned.pin.binding, operation)
                || pinned.pin.binding != expected_attempt.binding
                || pinned.pin.attempt_id != expected_attempt.attempt_id
                || pinned.pin.issued_unix != expected_attempt.issued_unix
                || pinned.pin.receipt != *expected_receipt
            {
                return Err(());
            }
        }
        WireResult::Verified(verified) => {
            validate_binding(&verified.binding).map_err(|_| ())?;
            let operation = request.operation.as_ref().ok_or(())?;
            let pin = request.expected_pin.as_ref().ok_or(())?;
            if verified.attempt_id.is_nil()
                || !binding_matches_request(&verified.binding, operation)
                || verified.binding != pin.binding
                || verified.attempt_id != pin.attempt_id
            {
                return Err(());
            }
        }
        WireResult::Dispatched(dispatched) => {
            validate_binding(&dispatched.binding).map_err(|_| ())?;
            let operation = request.operation.as_ref().ok_or(())?;
            let pin = request.expected_pin.as_ref().ok_or(())?;
            if dispatched.attempt_id.is_nil()
                || !binding_matches_request(&dispatched.binding, operation)
                || dispatched.binding != pin.binding
                || dispatched.attempt_id != pin.attempt_id
            {
                return Err(());
            }
        }
        WireResult::Aborted(aborted) => {
            validate_binding(&aborted.binding).map_err(|_| ())?;
            let operation = request.operation.as_ref().ok_or(())?;
            if !binding_matches_request(&aborted.binding, operation) || aborted.blockers.len() > 32
            {
                return Err(());
            }
            if aborted.released != aborted.blockers.is_empty() {
                return Err(());
            }
        }
        WireResult::ReleaseResult(released) => {
            if released.blockers.len() > 32 {
                return Err(());
            }
            if released.released != released.blockers.is_empty() {
                return Err(());
            }
        }
        WireResult::Reconciled(reconciled) => {
            let evidence = request.reconcile.as_ref().ok_or(())?;
            if reconciled.outcome != evidence.outcome() || reconciled.blockers.len() > 32 {
                return Err(());
            }
            if reconciled.released != reconciled.blockers.is_empty() {
                return Err(());
            }
        }
    }
    Ok(())
}

fn validate_pinned_response(pin: &WirePinnedSnapshot) -> Result<(), ()> {
    if pin.attempt_id.is_nil() || pin.issued_unix <= 0 || pin.issued_unix > 9_999_999_999 {
        return Err(());
    }
    validate_binding(&pin.binding).map_err(|_| ())?;
    check_receipt_for_attempt(&pin.receipt, &pin.binding, pin.attempt_id, pin.issued_unix)
        .map_err(|_| ())?;
    Ok(())
}

fn validate_response(reply: WireResponse, request: &ValidatedRequest) -> Result<WireResponse, ()> {
    if reply.version != PROTOCOL_VERSION || reply.request_id != request.request_id {
        return Err(());
    }
    if reply.ok {
        if reply.error.is_some() {
            return Err(());
        }
        let result = reply.result.as_ref().ok_or(())?;
        if result.command() != request.command {
            return Err(());
        }
        validate_result(result, request)?;
    } else {
        if reply.result.is_some() {
            return Err(());
        }
        let error = reply.error.as_ref().ok_or(())?;
        if error_kind(&error.code) != Some(error.kind) {
            return Err(());
        }
    }
    Ok(reply)
}

#[derive(Debug)]
enum ClientError {
    Transport(TransportError),
    RequestInvalid,
    RequestTooLarge,
    RequestTimeout,
    ConfigInvalid,
}

impl ClientError {
    const fn code(&self) -> &'static str {
        match self {
            Self::Transport(error) => (*error).code(),
            Self::RequestInvalid => "request_invalid",
            Self::RequestTooLarge => "request_too_large",
            Self::RequestTimeout => "request_timeout",
            Self::ConfigInvalid => "config_invalid",
        }
    }
}

fn read_config_bounded(path: &Path) -> Result<String, ClientError> {
    let file = File::open(path).map_err(|_| ClientError::ConfigInvalid)?;
    let mut bytes = Vec::new();
    let mut limited = file.take((MAX_CONFIG_BYTES + 1) as u64);
    limited
        .read_to_end(&mut bytes)
        .map_err(|_| ClientError::ConfigInvalid)?;
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(ClientError::ConfigInvalid);
    }
    String::from_utf8(bytes).map_err(|_| ClientError::ConfigInvalid)
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ClientConfig {
    attachments: ClientAttachments,
    deployment: ClientDeployment,
}

#[derive(Deserialize)]
#[serde(default)]
struct ClientAttachments {
    blob_dir: PathBuf,
}

impl Default for ClientAttachments {
    fn default() -> Self {
        Self {
            blob_dir: PathBuf::from("data/attachments"),
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ClientDeployment {
    kind: DeploymentKind,
}

fn client_layout(config_path: &Path) -> Result<TransportLayout, ClientError> {
    let text = read_config_bounded(config_path)?;
    let parsed: ClientConfig = toml::from_str(&text).map_err(|_| ClientError::ConfigInvalid)?;
    if parsed.deployment.kind != DeploymentKind::Installer {
        return Err(ClientError::Transport(
            TransportError::UnsupportedDeployment,
        ));
    }
    let mut blob_dir = parsed.attachments.blob_dir;
    if blob_dir.is_relative() {
        let base = config_path.parent().unwrap_or_else(|| Path::new("."));
        blob_dir = base.join(blob_dir);
    }
    let store_dir = installer_record_store_dir_for(parsed.deployment.kind, &blob_dir)
        .map_err(|_| ClientError::Transport(TransportError::LayoutInvalid))?;
    Ok(TransportLayout { store_dir })
}

fn read_stdin_bounded() -> Result<Vec<u8>, ClientError> {
    let stdin = std::io::stdin();
    match read_fd_bounded(
        stdin.as_fd(),
        MAX_REQUEST_BYTES,
        Instant::now() + IO_TIMEOUT,
    ) {
        Ok(bytes) => Ok(bytes),
        Err(FdReadError::TooLarge) => Err(ClientError::RequestTooLarge),
        Err(FdReadError::Timeout) => Err(ClientError::RequestTimeout),
        Err(FdReadError::Io) => Err(ClientError::RequestInvalid),
    }
}

async fn run_client_inner(config_path: &Path) -> Result<u8, ClientError> {
    let layout = client_layout(config_path)?;
    let input = read_stdin_bounded()?;
    let wire = parse_request_bytes(&input).map_err(|()| ClientError::RequestInvalid)?;
    if wire.request_id.is_nil() {
        return Err(ClientError::RequestInvalid);
    }
    let validated = validate_request(&wire).map_err(|_| ClientError::RequestInvalid)?;
    let bytes = serde_json::to_vec(&wire).map_err(|_| ClientError::RequestInvalid)?;
    if bytes.len() > MAX_REQUEST_BYTES {
        return Err(ClientError::RequestTooLarge);
    }
    let expected_uid = geteuid().as_raw();
    validate_client_layout(&layout, expected_uid).map_err(ClientError::Transport)?;
    let mut stream = timeout(IO_TIMEOUT, UnixStream::connect(layout.socket()))
        .await
        .map_err(|_| ClientError::Transport(TransportError::Unavailable))?
        .map_err(|_| ClientError::Transport(TransportError::Unavailable))?;
    if !peer_uid_matches(peer_uid(&stream), expected_uid) {
        return Err(ClientError::Transport(TransportError::PeerRejected));
    }
    let written = timeout(IO_TIMEOUT, async {
        stream.write_all(&bytes).await?;
        stream.shutdown().await
    })
    .await;
    if !matches!(written, Ok(Ok(()))) {
        return Ok(uncertain_exit());
    }
    let reply_bytes = match read_response_frame(&mut stream).await {
        Ok(bytes) => bytes,
        Err(_) => return Ok(uncertain_exit()),
    };
    let reply = match parse_response_bytes(&reply_bytes) {
        Ok(reply) => reply,
        Err(()) => return Ok(uncertain_exit()),
    };
    let reply = match validate_response(reply, &validated) {
        Ok(reply) => reply,
        Err(()) => return Ok(uncertain_exit()),
    };
    let mut line = match serde_json::to_vec(&reply) {
        Ok(line) => line,
        Err(_) => return Ok(uncertain_exit()),
    };
    line.push(b'\n');
    let stdout = std::io::stdout();
    if write_fd_bounded(stdout.as_fd(), &[&line], Instant::now() + IO_TIMEOUT).is_err() {
        return Ok(uncertain_exit());
    }
    if reply.result.as_ref().is_some_and(WireResult::is_waiting) {
        return Ok(3);
    }
    match reply.error.as_ref() {
        Some(error) if error.kind == ErrorKind::Uncertain => Ok(4),
        Some(_) => Ok(1),
        None => Ok(0),
    }
}

pub async fn run_client(config: &Path) -> u8 {
    match run_client_inner(config).await {
        Ok(code) => code,
        Err(error) => {
            write_stderr_code(error.code());
            2
        }
    }
}
