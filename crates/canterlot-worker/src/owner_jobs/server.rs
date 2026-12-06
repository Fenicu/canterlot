//! Сокет `jobs.sock`: принимает задачи владельца и отдаёт их итоги.

use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::watch,
    task::JoinHandle,
};

use super::{ClientMessage, Hub, JobSpec, Refusal, ServerMessage, Store, decode, encode};
use crate::jobs::origin::{Origin, job_origin};

/// Предел одной строки: команда оболочки до 64 КиБ плюс обвязка.
const MAX_LINE: u64 = 256 * 1024;
const BIND_RETRY: Duration = Duration::from_secs(2);
/// Хаб не ответил на `OwnerJobSubmit`: задача не принята.
const HUB_REPLY: Duration = Duration::from_secs(30);

/// Участники работающих исполнений (pid и время старта супервизора и CLI): процесс под любым из
/// них — часть исполнения, то есть сессия агента, а не терминал владельца.
pub type Executions = Arc<dyn Fn() -> Vec<(u32, u64)> + Send + Sync>;

pub struct OwnerJobServer {
    task: JoinHandle<()>,
}

impl OwnerJobServer {
    /// `executions` отвечает, кто сейчас считается исполнением: сокет не принимает задачи от
    /// процессов внутри них и внутри чужих задач на месте из каталога данных `store`
    /// (`job run` для владельца, а не для агентов; см. `connection`).
    pub fn start(
        socket: PathBuf,
        store: Arc<Store>,
        hub: Arc<dyn Hub>,
        executions: Executions,
        shutdown: watch::Receiver<bool>,
    ) -> Self {
        // Первая попытка сразу: сокет появляется к возврату из `start`, повторы — в задаче.
        let first = bind(&socket).ok();
        Self {
            task: tokio::spawn(serve(socket, first, store, hub, executions, shutdown)),
        }
    }
}

impl Drop for OwnerJobServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Сокет с правами 0600 в каталоге 0700. Живой сокет другого процесса — отказ.
fn bind(socket: &Path) -> io::Result<UnixListener> {
    let directory = socket
        .parent()
        .ok_or_else(|| io::Error::other("socket has no parent"))?;
    if !directory.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
    }
    if fs::symlink_metadata(socket).is_ok() {
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "jobs socket is served by another process",
            ));
        }
        fs::remove_file(socket)?;
    }
    let listener = std::os::unix::net::UnixListener::bind(socket)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    UnixListener::from_std(listener)
}

async fn serve(
    socket: PathBuf,
    first: Option<UnixListener>,
    store: Arc<Store>,
    hub: Arc<dyn Hub>,
    executions: Executions,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut first = first;
    let listener = loop {
        if let Some(listener) = first.take() {
            break listener;
        }
        match bind(&socket) {
            Ok(listener) => break listener,
            Err(error) => {
                tracing::warn!(%error, socket = %socket.display(), "jobs socket unavailable, retrying");
            }
        }
        tokio::select! {
            () = tokio::time::sleep(BIND_RETRY) => {}
            _ = shutdown.wait_for(|stop| *stop) => return,
        }
    };
    tracing::info!(socket = %socket.display(), "jobs socket listening");
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                let (store, hub, executions) = (store.clone(), hub.clone(), executions.clone());
                connections.spawn(async move {
                    if let Err(error) = connection(stream, store, hub, executions).await {
                        tracing::debug!(%error, "jobs connection ended");
                    }
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            _ = shutdown.wait_for(|stop| *stop) => return,
        }
    }
}

async fn send(stream: &mut UnixStream, message: ServerMessage) -> io::Result<()> {
    stream.write_all(encode(message).as_bytes()).await
}

fn refused(refusal: Refusal) -> ServerMessage {
    ServerMessage::Refused {
        code: refusal.code,
        message: refusal.message,
    }
}

/// Проверка, которую воркер делает сам: без неё хаб получил бы очевидно негодное.
fn check(spec: &JobSpec) -> Result<(), Refusal> {
    if spec.title.trim().is_empty() || spec.title.chars().count() > 200 {
        return Err(Refusal::new("bad_spec", "title must be 1..200 characters"));
    }
    if spec.shell.trim().is_empty() || spec.shell.len() > 64 * 1024 {
        return Err(Refusal::new(
            "bad_spec",
            "shell must be a non-empty command up to 64 KiB",
        ));
    }
    let Some(source) = &spec.source else {
        return Err(Refusal::new(
            "bad_spec",
            "owner jobs run on a staged source: source is required",
        ));
    };
    if source.rev.len() != 40 || !source.rev.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Refusal::new(
            "bad_spec",
            "source rev must be a full 40-hex sha",
        ));
    }
    Ok(())
}

/// Процесс `pid` — не терминал владельца: он внутри исполнения, предпроверки расписания или
/// чужой задачи на месте.
fn foreign(pid: u32, executions: &[(u32, u64)], store: &Store) -> bool {
    if crate::containment::descends_from_any(pid, executions) {
        return true;
    }
    // Предпроверка расписания: её запускает воркер, и по списку исполнений она не видна.
    let prechecks = crate::machine::precheck::live_members();
    if crate::containment::descends_from_any(pid, &prechecks) {
        tracing::warn!(
            kind = "owner_job_peer_refused",
            pid,
            "jobs socket peer belongs to a schedule precheck"
        );
        return true;
    }
    match job_origin(store.data_dir(), pid, |job_id| store.was_submitted(job_id)) {
        Origin::Clear => false,
        Origin::Job(job_id) => {
            tracing::warn!(
                kind = "owner_job_peer_refused",
                pid,
                job_id,
                "jobs socket peer belongs to an in-place job"
            );
            true
        }
        Origin::Unknown => true,
    }
}

async fn connection(
    stream: UnixStream,
    store: Arc<Store>,
    hub: Arc<dyn Hub>,
    executions: Executions,
) -> io::Result<()> {
    // `job run` запускает работу на других машинах и выбирает домен по пути исходников:
    // это дело владельца в его терминале. Сессия агента (процесс внутри исполнения или задачи
    // на месте, которую подал не этот сокет) получает отказ на любое сообщение. Процесс без
    // читаемого pid или с чужим uid — тоже отказ.
    let denied = match stream.peer_cred() {
        Ok(peer) => match peer.pid().and_then(|pid| u32::try_from(pid).ok()) {
            Some(pid) => {
                let roots = executions();
                let store = store.clone();
                peer.uid() != rustix::process::getuid().as_raw()
                    || tokio::task::spawn_blocking(move || foreign(pid, &roots, &store))
                        .await
                        .unwrap_or(true)
            }
            None => true,
        },
        Err(_) => true,
    };
    let mut stream = BufReader::new(stream);
    loop {
        let mut line = String::new();
        let read = (&mut stream).take(MAX_LINE).read_line(&mut line).await?;
        if read == 0 {
            return Ok(());
        }
        if !line.ends_with('\n') {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
        }
        let message = match decode::<ClientMessage>(&line) {
            Ok(message) => message,
            Err(error) => {
                let reply = refused(Refusal::new("protocol", error));
                send(stream.get_mut(), reply).await?;
                return Ok(());
            }
        };
        if denied {
            let reply = refused(Refusal::new(
                "not_allowed",
                "job run is for the owner's terminal: sessions running inside an execution cannot submit jobs",
            ));
            send(stream.get_mut(), reply).await?;
            return Ok(());
        }
        match message {
            ClientMessage::Submit { spec } => {
                let reply = match check(&spec) {
                    Err(refusal) => refused(refusal),
                    Ok(()) => {
                        let json = serde_json::to_string(&spec).map_err(io::Error::other)?;
                        match tokio::time::timeout(HUB_REPLY, hub.submit(json)).await {
                            Ok(Ok(job_id)) => {
                                let job_id = job_id.to_string();
                                // До ответа: задача на этой машине может стартовать сразу.
                                if let Err(error) = store.mark_submitted(&job_id) {
                                    tracing::warn!(
                                        kind = "owner_job_mark_failed",
                                        error = ?error.kind(),
                                        job_id,
                                        "the job cannot submit further jobs from this machine"
                                    );
                                }
                                ServerMessage::Accepted { job_id }
                            }
                            Ok(Err(refusal)) => refused(refusal),
                            Err(_) => refused(Refusal::new(
                                "hub_unavailable",
                                "the hub did not answer in time",
                            )),
                        }
                    }
                };
                send(stream.get_mut(), reply).await?;
            }
            ClientMessage::Wait { job_id } => match store.wait(&job_id).await {
                Some(finished) => {
                    send(stream.get_mut(), ServerMessage::Finished(finished)).await?;
                    return Ok(());
                }
                None => {
                    let reply = refused(Refusal::new("bad_job_id", "job id is not a UUID"));
                    send(stream.get_mut(), reply).await?;
                    return Ok(());
                }
            },
        }
    }
}
