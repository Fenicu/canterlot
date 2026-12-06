//! Надзиратель `serve`: unix-сокет, диктовки по одной, движок в дочернем процессе.

use std::collections::VecDeque;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::Instant;

use crate::config::Config;
use crate::dictation::{ClientMsg, Dictation, EngineFate, FinalReason, Sink, percentile};
use crate::engine::{ChildEngine, ChildSpec, Event, Loaded, Mode, Request};
use crate::frame::{self, Frame, FrameError, KIND_JSON, ReadLimits};
use crate::live::{Params, RATE, Update};

const HANDSHAKE: Duration = Duration::from_secs(5);
const UNLOAD_WAIT: Duration = Duration::from_secs(5);
const CLIENT_QUEUE: usize = 64;

#[derive(Debug, Default, Clone)]
struct Status {
    warm: bool,
    mode: Option<Mode>,
    busy: bool,
    load_error: Option<String>,
}

/// Фаза общей загрузки движка. Подписчики получают её через watch.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LoadPhase {
    Loading,
    Ready,
    Failed(String),
}

/// Сигнал конца фоновой загрузки.
type LoadWait = watch::Receiver<LoadPhase>;

/// Состояние движка целиком: холодный, грузится или готов. Одно поле под одним
/// замком: проверка «уже грузится» и запуск новой загрузки не разъезжаются.
#[derive(Default)]
enum EngineState {
    /// Холодный движок: следующая загрузка запустит новый дочерний процесс.
    #[default]
    Cold,
    Loading {
        wait: LoadWait,
    },
    Ready {
        engine: Box<ChildEngine>,
        loaded: Loaded,
    },
}

#[derive(Default)]
struct Slot {
    state: EngineState,
}

pub struct Server {
    config: Config,
    spec: ChildSpec,
    /// Идентификатор модели из манифеста: `health.model`.
    model_id: String,
    /// Движок и его загрузка: один замок на состояние и занятость диктовкой.
    slot: tokio::sync::Mutex<Slot>,
    waiting: AtomicUsize,
    status: Mutex<Status>,
    epoch: AtomicU64,
    next_conn: AtomicU64,
    stop: watch::Sender<bool>,
}

impl Server {
    pub fn new(config: Config, spec: ChildSpec, model_id: String) -> Arc<Server> {
        Arc::new(Server {
            config,
            spec,
            model_id,
            slot: tokio::sync::Mutex::new(Slot::default()),
            waiting: AtomicUsize::new(0),
            status: Mutex::new(Status::default()),
            epoch: AtomicU64::new(0),
            next_conn: AtomicU64::new(1),
            stop: watch::channel(false).0,
        })
    }

    /// Привязка сокета. Оставшийся от прошлого запуска файл удаляется, если его никто не слушает.
    pub async fn bind(path: &Path) -> std::io::Result<UnixListener> {
        if path.exists() {
            if UnixStream::connect(path).await.is_ok() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!("{} уже слушает другая служба", path.display()),
                ));
            }
            std::fs::remove_file(path)?;
        }
        let listener = UnixListener::bind(path)?;
        // UMask службы (0077) закрыл бы сокет от группы canterlot, через которую
        // подключается хаб. Права ставятся явно, независимо от umask.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
        Ok(listener)
    }

    /// Принимает соединения, пока не придёт `shutdown`.
    pub async fn run(self: Arc<Self>, listener: UnixListener) {
        let mut stop = self.stop.subscribe();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let me = self.clone();
                    tokio::spawn(async move { me.handle(stream).await });
                }
                _ = stop.wait_for(|s| *s) => break,
            }
        }
        // Активная диктовка видит stop сама; здесь только ждём слот и выключаем движок.
        let mut slot = self.slot.lock().await;
        let engine = match std::mem::replace(&mut slot.state, EngineState::Cold) {
            EngineState::Ready { engine, .. } => Some(engine),
            // Идущая загрузка увидит stop сама и погасит свой процесс.
            other => {
                slot.state = other;
                None
            }
        };
        if let Some(engine) = engine {
            log_unload("shutdown", engine.shutdown(UNLOAD_WAIT).await);
        }
    }

    pub fn shutdown(&self) {
        let _ = self.stop.send(true);
    }

    pub fn health(&self) -> serde_json::Value {
        let st = self.status.lock().unwrap().clone();
        json!({
            "type": "health",
            "ok": st.load_error.is_none(),
            "engine": if st.warm { "warm" } else { "cold" },
            "mode": st.mode.map(Mode::as_str),
            "model": self.model_id,
            "busy": st.busy,
        })
    }

    /// `warm`: запустить загрузку холодного движка и не ждать её. Идущая диктовка
    /// сама взведёт срок выгрузки, а идущая загрузка уже одна.
    fn warm(self: &Arc<Self>) {
        let Ok(mut slot) = self.slot.try_lock() else {
            return;
        };
        self.reap_dead_ready(&mut slot);
        if matches!(slot.state, EngineState::Ready { .. }) {
            drop(slot);
            self.arm_unload();
        } else if matches!(slot.state, EngineState::Cold) {
            self.reserve_load(&mut slot);
        }
    }

    /// Готовый движок мог умереть без запроса (OOM, падение). Замечаем это до
    /// диктовки: мёртвого ребёнка убираем, следующая загрузка создаст нового.
    fn reap_dead_ready(&self, slot: &mut Slot) {
        let (dead, status) = match &mut slot.state {
            EngineState::Ready { engine, .. } => {
                let status = engine.try_exit_status();
                (status.is_some() || engine.zombie(), status)
            }
            _ => (false, None),
        };
        if !dead {
            return;
        }
        match status {
            Some(status) => log_unload("dead", exit_how(status)),
            None => tracing::warn!(
                kind = "engine_exited",
                reason = "dead",
                "engine process exited"
            ),
        }
        slot.state = EngineState::Cold;
        self.set_status(|s| {
            s.warm = false;
            s.mode = None;
        });
    }

    /// Зарезервировать единственную загрузку под уже взятым замком слота.
    /// Возвращает сигнал её конца; `None` — движок не запустился.
    fn reserve_load(self: &Arc<Self>, slot: &mut Slot) -> Option<LoadWait> {
        if let EngineState::Loading { wait } = &slot.state {
            return Some(wait.clone());
        }
        if matches!(slot.state, EngineState::Ready { .. }) {
            return None;
        }
        let engine = match ChildEngine::spawn(&self.spec) {
            Ok(engine) => engine,
            Err(e) => {
                tracing::warn!(kind = "engine_spawn_failed", error = %e, "engine process failed to start");
                self.set_status(|s| s.load_error = Some("spawn_failed".to_owned()));
                return None;
            }
        };
        tracing::info!(
            kind = "engine_spawned",
            pid = engine.pid,
            "engine process started"
        );
        if engine.link.tx.send(Request::Load).is_err() {
            tracing::warn!(
                kind = "engine_spawn_failed",
                "engine process closed its input"
            );
            self.set_status(|s| s.load_error = Some("spawn_failed".to_owned()));
            return None;
        }
        let (tx, rx) = watch::channel(LoadPhase::Loading);
        slot.state = EngineState::Loading { wait: rx.clone() };
        let me = self.clone();
        tokio::spawn(async move { me.load_task(tx, engine).await });
        Some(rx)
    }

    /// Единственная загрузка: ждёт движок со своим сроком, публикует итог всем
    /// подписчикам и возвращает слот в `Cold` при сбое, чтобы следующий запрос
    /// мог повторить загрузку.
    async fn load_task(self: Arc<Self>, done: watch::Sender<LoadPhase>, mut engine: ChildEngine) {
        let mut stop = self.stop.subscribe();
        let outcome = tokio::select! {
            result = tokio::time::timeout(
                self.config.limits.load_deadline,
                wait_loaded(&mut engine),
            ) => match result {
                Ok(result) => result,
                Err(_) => Err("load_timeout".to_owned()),
            },
            _ = stop.wait_for(|s| *s) => Err("shutdown".to_owned()),
        };
        match outcome {
            Ok(loaded) => {
                let mode = loaded.mode;
                let mut slot = self.slot.lock().await;
                slot.state = EngineState::Ready {
                    engine: Box::new(engine),
                    loaded: loaded.clone(),
                };
                drop(slot);
                self.set_status(|s| {
                    s.warm = true;
                    s.mode = Some(mode);
                    s.load_error = None;
                });
                tracing::info!(
                    kind = "engine_loaded",
                    reason = "load",
                    mode = mode.as_str(),
                    stream = loaded.stream_available,
                    load_ms = loaded.load_ms,
                    hash_ms = loaded.hash_ms,
                    parse_ms = loaded.parse_ms,
                    sessions_ms = loaded.sessions_ms,
                    warmup_ms = loaded.warmup_ms,
                    cache = loaded.cache.as_deref().unwrap_or(""),
                    vram_mib = loaded.vram_mib.unwrap_or(0),
                    gpu_error = loaded.gpu_error.as_deref().unwrap_or(""),
                    "engine loaded"
                );
                self.arm_unload();
                let _ = done.send(LoadPhase::Ready);
            }
            Err(code) => {
                engine.kill().await;
                let mut slot = self.slot.lock().await;
                slot.state = EngineState::Cold;
                drop(slot);
                self.set_status(|s| {
                    s.warm = false;
                    s.mode = None;
                    s.load_error = Some("load_failed".to_owned());
                });
                tracing::warn!(kind = "engine_load_failed", code = %code, "engine load failed");
                let _ = done.send(LoadPhase::Failed(code));
            }
        }
    }

    /// Взвести срок выгрузки: новый номер поколения отменяет прежний таймер.
    fn arm_unload(self: &Arc<Self>) {
        let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let me = self.clone();
        tokio::spawn(async move { me.unload_after_idle(epoch).await });
    }

    async fn handle(self: Arc<Self>, stream: UnixStream) {
        let conn = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let uid = stream.peer_cred().map(|c| c.uid()).unwrap_or(u32::MAX);
        let (mut rd, mut wr) = stream.into_split();
        let first = tokio::time::timeout(HANDSHAKE, frame::read_frame(&mut rd, ReadLimits::CLIENT));
        let start = match first.await {
            Ok(Ok(Frame::Json(bytes))) => serde_json::from_slice::<First>(&bytes).ok(),
            _ => None,
        };
        let start = match start {
            Some(First::Health) => {
                let _ = frame::write_json(&mut wr, &self.health()).await;
                return;
            }
            Some(First::Warm) => {
                self.warm();
                let _ = frame::write_json(&mut wr, &self.health()).await;
                return;
            }
            Some(First::Start(s)) => s,
            None => {
                let _ = frame::write_json(&mut wr, &error_json("bad_request")).await;
                return;
            }
        };
        let started = Instant::now();
        if start.protocol != 1 {
            let _ = frame::write_json(&mut wr, &error_json("bad_request")).await;
            return;
        }
        if start.sample_rate != 16_000 || start.format != "s16le" {
            let _ = frame::write_json(&mut wr, &error_json("bad_audio")).await;
            return;
        }
        let client: String = start.client.chars().take(64).collect();
        self.dictation(conn, uid, client, started, rd, wr).await;
    }

    async fn dictation(
        self: Arc<Self>,
        conn: u64,
        uid: u32,
        client: String,
        started: Instant,
        rd: OwnedReadHalf,
        wr: OwnedWriteHalf,
    ) {
        let (failed_tx, failed_rx) = watch::channel(false);
        let outbox = Arc::new(OutboxShared::default());
        let writer = tokio::spawn(writer_task(
            outbox.clone(),
            wr,
            self.config.limits.write_timeout,
            failed_tx,
        ));
        let mut sink = SocketSink {
            outbox: outbox.clone(),
        };
        let (client_tx, mut client_rx) = mpsc::channel(CLIENT_QUEUE);
        let reader = tokio::spawn(reader_task(rd, client_tx));

        // Движок берётся только готовым: холодный старт и присоединение к идущей
        // загрузке идут одним путём, а звук всё это время читается в prefetched.
        let mut prefetched = Prefetched::default();
        let mut slot = match self
            .wait_engine(conn, &mut sink, &mut client_rx, &mut prefetched, started)
            .await
        {
            Ok(slot) => slot,
            Err(err) => {
                match err {
                    WaitError::Busy => sink.error("busy"),
                    WaitError::StartTimeout => sink.error("start_timeout"),
                    WaitError::Unavailable => {
                        sink.error("engine_unavailable");
                        tracing::info!(
                            kind = "dictation_finished",
                            conn,
                            outcome = "engine_unavailable",
                            "dictation finished"
                        );
                    }
                    WaitError::Cancelled => {
                        // Отмена во время загрузки: диктовка ещё не начиналась,
                        // но строка журнала нужна та же, что и у обычной отмены.
                        tracing::info!(
                            kind = "dictation_finished",
                            conn,
                            outcome = "cancel",
                            "dictation finished"
                        );
                    }
                    WaitError::Client(code) => sink.error(code),
                }
                outbox.close();
                reader.abort();
                let _ = writer.await;
                return;
            }
        };
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.set_status(|s| s.busy = true);
        tracing::info!(
            kind = "dictation_started",
            conn,
            uid,
            client = %client,
            warm = true,
            "dictation started"
        );

        let outcome = {
            let EngineState::Ready { engine, loaded } = &mut slot.state else {
                unreachable!("wait_engine returns a ready engine");
            };
            let d = Dictation {
                link: &mut engine.link,
                loaded: Some(loaded.clone()),
                params: Params::from_config(&self.config.live),
                limits: self.config.limits.clone(),
                started,
                writer_failed: Some(failed_rx),
                stop: Some(self.stop.subscribe()),
                sink,
            };
            d.run(client_rx, prefetched.messages).await.0
        };
        reader.abort();
        outbox.close();

        let load_error = (outcome.result == "engine_unavailable").then(|| "load_failed".to_owned());
        let (warm, mode) = match outcome.fate {
            EngineFate::Keep => {
                if let EngineState::Ready { loaded, .. } = &mut slot.state
                    && let Some(l) = outcome.loaded.clone()
                {
                    *loaded = l;
                }
                let mode = match &slot.state {
                    EngineState::Ready { loaded, .. } => Some(loaded.mode),
                    _ => None,
                };
                (mode.is_some(), mode)
            }
            EngineFate::Kill(reason) => {
                let engine = match std::mem::replace(&mut slot.state, EngineState::Cold) {
                    EngineState::Ready { engine, .. } => Some(engine),
                    _ => None,
                };
                if let Some(engine) = engine {
                    engine.kill().await;
                }
                tracing::info!(kind = "engine_killed", reason, "engine process killed");
                (false, None)
            }
        };
        self.set_status(|s| {
            s.busy = false;
            s.warm = warm;
            s.mode = mode;
            if warm {
                s.load_error = None;
            } else if load_error.is_some() {
                s.load_error = load_error.clone();
            }
        });
        let st = &outcome.stats;
        tracing::info!(
            kind = "dictation_finished",
            conn,
            outcome = outcome.result,
            mode = mode.map(Mode::as_str).unwrap_or(""),
            audio_ms = outcome.audio_samples / 16,
            frames = outcome.frames,
            segments = st.segments,
            forced_cuts = st.forced_cuts,
            commits = st.commits,
            tentatives = st.tentatives,
            stale = st.stale,
            stale_stream_events = st.stale_stream_events,
            stream_lag_max_ms = st.stream_lag_max_ms,
            tentative_p50_ms = percentile(&st.tentative_ms, 50),
            tentative_p90_ms = percentile(&st.tentative_ms, 90),
            commit_p50_ms = percentile(&st.commit_ms, 50),
            commit_p90_ms = percentile(&st.commit_ms, 90),
            listening_ms = outcome
                .listening_after
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            final_ms = outcome
                .final_after_finish
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            "dictation finished"
        );
        drop(slot);
        if warm {
            self.arm_unload();
        }
        let _ = writer.await;
    }

    /// Взять слот под диктовку: готовый движок, старт загрузки или присоединение
    /// к ней. Во время ожидания звук складывается в `prefetched`, а не копится в
    /// канале клиента.
    async fn wait_engine<'a>(
        self: &'a Arc<Self>,
        conn: u64,
        sink: &mut SocketSink,
        client: &mut mpsc::Receiver<ClientMsg>,
        prefetched: &mut Prefetched,
        started: Instant,
    ) -> Result<tokio::sync::MutexGuard<'a, Slot>, WaitError> {
        let deadline = started
            + self
                .config
                .limits
                .start_deadline
                .max(self.config.limits.load_deadline);
        let mut held = None;
        loop {
            let mut slot = match held.take() {
                Some(slot) => slot,
                None => match self.slot.try_lock() {
                    Ok(slot) => slot,
                    Err(_) => {
                        // Ждать может только одна диктовка, следующая сразу получает busy.
                        if self
                            .waiting
                            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                            .is_err()
                        {
                            tracing::info!(
                                kind = "speech_busy",
                                conn,
                                "dictation refused: engine busy"
                            );
                            return Err(WaitError::Busy);
                        }
                        sink.loading();
                        let wait = self.config.limits.queue_wait;
                        let acquired = tokio::time::timeout(wait, self.slot.lock()).await.ok();
                        self.waiting.store(0, Ordering::SeqCst);
                        match acquired {
                            Some(slot) => {
                                held = Some(slot);
                                continue;
                            }
                            None => {
                                tracing::info!(
                                    kind = "speech_busy",
                                    conn,
                                    "dictation refused: engine busy"
                                );
                                return Err(WaitError::Busy);
                            }
                        }
                    }
                },
            };
            self.reap_dead_ready(&mut slot);
            let wait = match &slot.state {
                EngineState::Ready { .. } => return Ok(slot),
                EngineState::Loading { wait } => wait.clone(),
                EngineState::Cold => match self.reserve_load(&mut slot) {
                    Some(wait) => wait,
                    None => return Err(WaitError::Unavailable),
                },
            };
            drop(slot);
            sink.loading();
            match self
                .join_load(&mut { wait }, client, prefetched, started, deadline)
                .await
            {
                JoinOutcome::Ready => continue,
                JoinOutcome::Failed => return Err(WaitError::Unavailable),
                JoinOutcome::Cancelled => return Err(WaitError::Cancelled),
                JoinOutcome::Client(code) => return Err(WaitError::Client(code)),
                JoinOutcome::Timeout => {
                    tracing::info!(
                        kind = "dictation_start_timeout",
                        conn,
                        "engine load did not finish"
                    );
                    return Err(WaitError::StartTimeout);
                }
            }
        }
    }

    /// Ждать общую загрузку, не переставая читать звук клиента. Пределы звука
    /// соблюдаются здесь же, чтобы буфер не рос без границы.
    async fn join_load(
        &self,
        wait: &mut LoadWait,
        client: &mut mpsc::Receiver<ClientMsg>,
        prefetched: &mut Prefetched,
        started: Instant,
        deadline: Instant,
    ) -> JoinOutcome {
        let max_samples = self.config.limits.max_audio.as_millis() as u64 * RATE / 1000;
        let max_lead_ms = self.config.limits.max_lead.as_millis() as u64;
        let mut finished = false;
        loop {
            match &*wait.borrow() {
                LoadPhase::Ready => return JoinOutcome::Ready,
                LoadPhase::Failed(_) => return JoinOutcome::Failed,
                LoadPhase::Loading => {}
            }
            tokio::select! {
                changed = wait.changed() => {
                    if changed.is_err() {
                        return JoinOutcome::Failed;
                    }
                }
                msg = client.recv(), if !finished => match msg {
                    Some(ClientMsg::Cancel) | None => return JoinOutcome::Cancelled,
                    Some(ClientMsg::Error(code)) => return JoinOutcome::Client(code),
                    Some(ClientMsg::Finish) => {
                        finished = true;
                        prefetched.messages.push_back(ClientMsg::Finish);
                    }
                    Some(ClientMsg::Audio(mut pcm)) => {
                        let audio_ms = (prefetched.samples + pcm.len() as u64) * 1000 / RATE;
                        let wall_ms = started.elapsed().as_millis() as u64;
                        if audio_ms > wall_ms + max_lead_ms {
                            return JoinOutcome::Client("bad_audio");
                        }
                        prefetched.frames += 1;
                        if prefetched.samples >= max_samples {
                            // Предел уже взят: полный проход всё равно кончит диктовку
                            // как too_long, поэтому звук дальше не копим.
                            finished = true;
                            prefetched.messages.push_back(ClientMsg::Audio(Vec::new()));
                            continue;
                        }
                        let room = (max_samples - prefetched.samples) as usize;
                        if pcm.len() >= room {
                            pcm.truncate(room);
                            finished = true;
                        }
                        prefetched.samples += pcm.len() as u64;
                        prefetched.messages.push_back(ClientMsg::Audio(pcm));
                    }
                },
                _ = tokio::time::sleep_until(deadline) => return JoinOutcome::Timeout,
            }
        }
    }

    async fn unload_after_idle(self: Arc<Self>, epoch: u64) {
        tokio::time::sleep(self.config.idle_unload).await;
        if self.epoch.load(Ordering::SeqCst) != epoch {
            return;
        }
        let Ok(mut slot) = self.slot.try_lock() else {
            return;
        };
        if self.epoch.load(Ordering::SeqCst) != epoch {
            return;
        }
        let engine = match std::mem::replace(&mut slot.state, EngineState::Cold) {
            EngineState::Ready { engine, .. } => engine,
            // Идущая загрузка сама взведёт срок после готовности.
            other => {
                slot.state = other;
                return;
            }
        };
        drop(slot);
        let result = engine.shutdown(UNLOAD_WAIT).await;
        // Статус раньше записи: тот, кто дождался `engine_unloaded` в журнале,
        // должен увидеть в health уже холодный движок.
        self.set_status(|s| {
            s.warm = false;
            s.mode = None;
        });
        log_unload("idle", result);
    }

    fn set_status(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status.lock().unwrap());
    }
}

/// Почему не удалось взять движок под диктовку.
enum WaitError {
    Busy,
    StartTimeout,
    Unavailable,
    Cancelled,
    Client(&'static str),
}

/// Итог ожидания общей загрузки.
enum JoinOutcome {
    Ready,
    Failed,
    Cancelled,
    Client(&'static str),
    Timeout,
}

/// Звук, прочитанный у клиента за время загрузки: отдаётся диктовке сразу,
/// как только движок готов.
#[derive(Default)]
struct Prefetched {
    messages: VecDeque<ClientMsg>,
    samples: u64,
    frames: u64,
}

/// Приготовить каталог кэша графов и починить `graphs/`, созданный старым
/// юнитом с `UMask=0117` (0660, без бита исполнения: по нему нельзя пройти).
/// Свою каталогу служба ставит 0700 независимо от umask.
pub fn prepare_cache_dir(cache_dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(cache_dir)?;
    ensure_owner_search(cache_dir)?;
    let graphs = cache_dir.join("graphs");
    std::fs::create_dir_all(&graphs)?;
    let meta = std::fs::metadata(&graphs)?;
    // Чужой каталог не трогаем: служба работает только со своим кэшем.
    if meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o700 != 0o700 {
        std::fs::set_permissions(&graphs, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Каталогу нужен бит исполнения владельца, иначе в него не войти.
fn ensure_owner_search(dir: &Path) -> io::Result<()> {
    let meta = std::fs::metadata(dir)?;
    if meta.mode() & 0o100 == 0 {
        let mode = meta.mode() | 0o100;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// Как завершился дочерний процесс: сигнал или обычный код выхода.
fn exit_how(status: std::process::ExitStatus) -> (&'static str, Option<i32>) {
    use std::os::unix::process::ExitStatusExt;
    if status.signal().is_some() {
        ("killed", None)
    } else {
        ("exited", status.code())
    }
}

/// Чистый выход движка — INFO; код не ноль, сигнал или SIGKILL — WARN.
fn log_unload(reason: &'static str, (how, code): (&'static str, Option<i32>)) {
    if how == "exited" && code == Some(0) {
        tracing::info!(
            kind = "engine_unloaded",
            reason,
            how,
            status = 0,
            "engine unloaded"
        );
    } else {
        tracing::warn!(
            kind = "engine_exited",
            reason,
            how,
            status = code.unwrap_or(-1),
            "engine did not exit cleanly"
        );
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum First {
    Start(Start),
    Health,
    Warm,
}

/// Ждёт итог загрузки движка; всё, что пришло до неё, к диктовке не относится.
async fn wait_loaded(engine: &mut ChildEngine) -> Result<Loaded, String> {
    loop {
        match engine.link.rx.recv().await {
            Some(Event::Loaded(loaded)) => return Ok(loaded),
            Some(Event::LoadFailed(code)) => return Err(code),
            Some(Event::Exited) | None => return Err("engine_exited".to_owned()),
            Some(_) => {}
        }
    }
}

#[derive(Deserialize)]
struct Start {
    #[serde(default)]
    protocol: u32,
    sample_rate: u32,
    format: String,
    #[serde(default)]
    client: String,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Control {
    Finish,
    Cancel,
}

fn error_json(code: &str) -> serde_json::Value {
    json!({"type": "error", "code": code})
}

/// Читатель сокета: проверка кадров и порядка сообщений.
async fn reader_task(mut rd: OwnedReadHalf, tx: mpsc::Sender<ClientMsg>) {
    let mut finished = false;
    loop {
        let msg = match frame::read_frame(&mut rd, ReadLimits::CLIENT).await {
            Err(FrameError::Closed) | Err(FrameError::Io(_)) => return,
            Err(FrameError::TooLarge { .. }) => ClientMsg::Error("bad_audio"),
            Err(FrameError::UnknownKind(_)) => ClientMsg::Error("bad_request"),
            Ok(Frame::Audio(bytes)) => {
                if finished {
                    ClientMsg::Error("bad_request")
                } else if bytes.is_empty() || bytes.len() % 2 != 0 {
                    ClientMsg::Error("bad_audio")
                } else {
                    ClientMsg::Audio(frame::pcm_from_bytes(&bytes))
                }
            }
            Ok(Frame::Json(bytes)) => match serde_json::from_slice::<Control>(&bytes) {
                Ok(Control::Finish) if !finished => {
                    finished = true;
                    ClientMsg::Finish
                }
                Ok(Control::Cancel) => ClientMsg::Cancel,
                _ => ClientMsg::Error("bad_request"),
            },
        };
        let stop = matches!(msg, ClientMsg::Error(_) | ClientMsg::Cancel);
        if tx.send(msg).await.is_err() || stop {
            return;
        }
    }
}

#[derive(Default)]
struct Outbox {
    queue: VecDeque<serde_json::Value>,
    text: Option<Update>,
    terminal: Option<serde_json::Value>,
    closed: bool,
}

#[derive(Default)]
struct OutboxShared {
    inner: Mutex<Outbox>,
    notify: Notify,
}

impl OutboxShared {
    fn push(&self, f: impl FnOnce(&mut Outbox)) {
        f(&mut self.inner.lock().unwrap());
        self.notify.notify_one();
    }
    fn close(&self) {
        self.push(|o| o.closed = true);
    }
}

struct SocketSink {
    outbox: Arc<OutboxShared>,
}

impl Sink for SocketSink {
    fn listening(&mut self, mode: Mode) {
        self.outbox.push(|o| {
            o.queue
                .push_back(json!({"type":"state","state":"listening","mode":mode.as_str()}))
        });
    }
    fn loading(&mut self) {
        self.outbox.push(|o| {
            o.queue
                .push_back(json!({"type":"state","state":"loading","mode":null}))
        });
    }
    fn text(&mut self, update: Update) {
        self.outbox.push(|o| o.text = Some(update));
    }
    fn final_text(&mut self, text: String, reason: FinalReason) {
        self.outbox.push(|o| {
            o.terminal = Some(json!({"type":"final","text":text,"reason":reason.as_str()}))
        });
    }
    fn error(&mut self, code: &'static str) {
        self.outbox.push(|o| {
            if o.terminal.is_none() {
                o.terminal = Some(error_json(code));
            }
        });
    }
}

/// Писатель: состояния по порядку, текст — только последний, затем итог или ошибка.
async fn writer_task(
    outbox: Arc<OutboxShared>,
    mut wr: OwnedWriteHalf,
    timeout: Duration,
    failed: watch::Sender<bool>,
) {
    let mut seq = 0u64;
    loop {
        let (msg, last) = {
            let mut o = outbox.inner.lock().unwrap();
            if let Some(m) = o.queue.pop_front() {
                (Some(m), false)
            } else if let Some(u) = o.text.take() {
                seq += 1;
                (
                    Some(
                        json!({"type":"text","committed":u.committed,"tentative":u.tentative,"seq":seq}),
                    ),
                    false,
                )
            } else if let Some(t) = o.terminal.take() {
                (Some(t), true)
            } else if o.closed {
                (None, true)
            } else {
                (None, false)
            }
        };
        match msg {
            Some(m) => {
                let ok = matches!(
                    tokio::time::timeout(timeout, frame::write_json(&mut wr, &m)).await,
                    Ok(Ok(()))
                );
                if !ok {
                    let _ = failed.send(true);
                    return;
                }
                if last {
                    let _ = wr.shutdown().await;
                    return;
                }
            }
            None if last => {
                let _ = wr.shutdown().await;
                return;
            }
            None => outbox.notify.notified().await,
        }
    }
}

/// Клиент `health`: ответ службы или ошибка соединения.
pub async fn query_health(socket: &Path) -> std::io::Result<serde_json::Value> {
    let mut stream = UnixStream::connect(socket).await?;
    frame::write_frame(&mut stream, KIND_JSON, br#"{"type":"health"}"#).await?;
    let f = tokio::time::timeout(
        Duration::from_secs(5),
        frame::read_frame(&mut stream, ReadLimits::SERVICE),
    )
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "нет ответа"))?
    .map_err(std::io::Error::other)?;
    match f {
        Frame::Json(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other),
        Frame::Audio(_) => Err(std::io::Error::other("неожиданный кадр")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// nextest запускает каждый тест отдельным процессом, поэтому umask здесь
    /// можно менять: он проверяет именно создание каталога, а не соседей.
    #[test]
    fn cache_graphs_survive_the_old_umask() {
        // Корень создаётся до смены umask: иначе 0117 снял бы с него
        // бит исполнения, и проверка не дошла бы до самого кэша.
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let old = unsafe { libc::umask(0o117) };
        let result = prepare_cache_dir(&cache);
        unsafe { libc::umask(old) };
        result.unwrap();

        let graphs = cache.join("graphs");
        let mode = std::fs::metadata(&graphs).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o700, "graphs/ должен быть проходим владельцем");
        // Каталог действительно открывается для записи, как у движка.
        std::fs::write(graphs.join("probe"), b"x").unwrap();
        let root_mode = std::fs::metadata(&cache).unwrap().mode() & 0o777;
        assert_ne!(root_mode & 0o100, 0, "у корня кэша есть бит исполнения");
    }

    #[test]
    fn cache_graphs_are_repaired_from_0660() {
        let root = tempfile::tempdir().unwrap();
        let graphs = root.path().join("graphs");
        std::fs::create_dir(&graphs).unwrap();
        std::fs::set_permissions(&graphs, std::fs::Permissions::from_mode(0o660)).unwrap();
        prepare_cache_dir(root.path()).unwrap();
        let mode = std::fs::metadata(&graphs).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[tokio::test]
    async fn socket_is_group_readable_after_bind() {
        let dir = tempfile::Builder::new()
            .prefix("cs")
            .tempdir_in("/tmp")
            .unwrap();
        let path = dir.path().join("speech.sock");
        let _listener = Server::bind(&path).await.unwrap();
        let mode = std::fs::metadata(&path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o660, "хаб подключается через группу canterlot");
    }
}
