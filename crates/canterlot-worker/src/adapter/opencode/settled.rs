//! Вертикальный путь доказательства устоявшегося хода за приватным opt-in.
//!
//! Выключенный (`settled_enabled = false` по умолчанию) адаптер не читает и не
//! пишет ничего лишнего: путь совпадает с обычным бит в бит. Включённый путь до
//! передачи снимает авторитетный префикс стабильным полным чтением, после
//! успешного `RunFinished` отдельным заданием вызывает `capture_settled_evidence`
//! и кладёт ровно одно доказательство в слот на один `take`. Неудача любого
//! шага только роняет доказательство: обычный ввод уже ушёл и не перепосылается,
//! ход завершается обычным `RunFinished` со всей статистикой, а доказательство
//! не сочиняется из обрывка.
//!
//! Готовое `RunFinished` удерживается короткой жёсткой завершающей фазой: пока
//! задача захвата не разрешится (успех, отказ или срок), события конца хода
//! не выходят наружу, поэтому доказательство доступно ровно в момент возврата
//! `RunFinished` из `next_event` — потребителю, записывающему его в журнал.
//! Прерывание, смерть процесса или смена владельца фазу снимают и отдают ход
//! обычным путём без доказательства.
//!
//! Доказательство не есть разрешение на будущий запуск: оно связывает снимок
//! на момент захвата — исполнение, поколение, процесс сервера-владельца,
//! каталог, хранилище и уже завершённый ход. Защищённый дочерний запуск позже
//! обязан заново подтвердить у живого владельца тот же префикс против текущей
//! головы и получить одноразовое разрешение там; статическая привязка этого
//! теста будущий запуск не доказывает и не заменяет.

use super::http::Http;
use super::permissions::PermissionMode;
use super::process::DataLayout;
use super::reconcile::capture::{
    CAPTURE_VERSION, LiveServer, OwnerIdleProof, PreTurnPrefix, SettledCaptureRequest,
    SettledEvidence, TransmissionOutcome, capture_settled_evidence,
};
use super::reconcile::full_history::{deadline_from_now, read_stable_full_history};
use crate::adapter::Transmission;
use crate::adapter::cli_version::CliVersion;
use crate::adapter::opencode::version::parse_version;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

/// Срок подготовки до передачи: короткий оппортунистический префлайт, дальше
/// ход уходит обычным путём без доказательства.
pub(super) const SETTLED_PRE_WAIT: Duration = Duration::from_secs(2);
/// Жёсткий срок завершающей фазы после `RunFinished`: дальше ход выходит без
/// доказательства. Тест ужимает поле адаптера, продакшн не меняет.
pub(super) const SETTLED_FINISH_WAIT: Duration = Duration::from_secs(5);
/// Потолок тела строгого чтения владельца (`/info`, активность, сессия, очередь).
const OWNER_READ_CAP: usize = 1024 * 1024;
/// Размер страницы захвата: общий с доказательным чтением.
pub(super) const SETTLED_PAGE_SIZE: usize = 100;

/// Ожидающий захвата ход: точные тело и префикс до передачи, эпоха владельца,
/// привязки запуска и снапшот настроек. Текст живёт только в памяти адаптера.
pub(super) struct SettledPending {
    pub(super) transmission: Transmission,
    pub(super) body: Value,
    pub(super) pre_turn: PreTurnPrefix,
    pub(super) epoch: String,
    pub(super) server_pid: u32,
    pub(super) server_start_ticks: u64,
    pub(super) execution_id: Uuid,
    pub(super) generation: u64,
    pub(super) cwd_digest: [u8; 32],
    pub(super) store_digest: [u8; 32],
    pub(super) workdir: PathBuf,
    pub(super) model: String,
    pub(super) effort: String,
    pub(super) mode: PermissionMode,
}

/// Итог фонового захвата: какое завершение и какая эпоха его произвели.
pub(super) struct SettledCaptureDone {
    pub(super) command: Uuid,
    pub(super) epoch: String,
    pub(super) evidence: Option<SettledEvidence>,
}

/// Привязки принятого доказательства до `take`: сверяются с текущим живым
/// состоянием адаптера в момент отдачи, а не верятся снимку задачи.
#[derive(Clone)]
pub(super) struct SettledBindings {
    pub(super) execution_id: Uuid,
    pub(super) generation: u64,
    pub(super) session_id: String,
    pub(super) cwd_digest: [u8; 32],
    pub(super) store_digest: [u8; 32],
    pub(super) server_pid: u32,
    pub(super) server_start_ticks: u64,
    pub(super) model: String,
    pub(super) effort: String,
    pub(super) mode: PermissionMode,
}

/// Фоновая задача, которая не переживает владельца: брошенный адаптер или
/// смена процесса снимают её, а не оставляют читателем чужой истории. Привязки
/// продублированы из `pending`, чтобы завершение сверялось с текущим состоянием
/// адаптера, а не только с входами самой задачи.
pub(super) struct SettledCaptureTask {
    pub(super) command: Uuid,
    pub(super) epoch: String,
    pub(super) execution_id: Uuid,
    pub(super) generation: u64,
    pub(super) session_id: String,
    pub(super) cwd_digest: [u8; 32],
    pub(super) store_digest: [u8; 32],
    pub(super) server_pid: u32,
    pub(super) server_start_ticks: u64,
    pub(super) model: String,
    pub(super) effort: String,
    pub(super) mode: PermissionMode,
    pub(super) deadline: Instant,
    handle: tokio::task::JoinHandle<Option<SettledEvidence>>,
}

impl Drop for SettledCaptureTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Единый путь ожидания задачи для обеих ветвей насоса: тот же абсолютный срок
/// `begin_settled_finish`, `None` — срок вышел, доказательство не принимается.
pub(super) async fn settled_branch(
    task: &mut Option<SettledCaptureTask>,
    deadline: Option<Instant>,
) -> Option<SettledCaptureDone> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, settled_done(task))
            .await
            .ok(),
        None => Some(settled_done(task).await),
    }
}

pub(super) async fn settled_done(task: &mut Option<SettledCaptureTask>) -> SettledCaptureDone {
    match task {
        Some(pending) => {
            let command = pending.command;
            let epoch = pending.epoch.clone();
            let evidence = (&mut pending.handle).await.ok().flatten();
            SettledCaptureDone {
                command,
                epoch,
                evidence,
            }
        }
        None => std::future::pending().await,
    }
}

/// Снимок сервера-владельца: процесс, версия и простаивание по его же виду.
struct OwnerSnapshot {
    server_pid: u32,
    ticks: u64,
    epoch: String,
    idle: bool,
}

fn left(deadline: Instant) -> Option<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    (!remaining.is_zero()).then_some(remaining)
}

fn path_digest(path: &Path) -> [u8; 32] {
    use std::os::unix::ffi::OsStrExt as _;
    Sha256::digest(path.as_os_str().as_bytes()).into()
}

/// Строгое чтение доказательства: прямой 200 без перенаправления и частичного
/// диапазона, разбор без ремонта суррогатов, тело под потолком.
async fn proof_get(http: &Http, path: &str, deadline: Instant) -> Option<Value> {
    http.get_bounded(path, left(deadline)?, OWNER_READ_CAP)
        .await
        .ok()
        .map(|(value, _)| value)
}

async fn owner_snapshot(
    http: &Http,
    session: &str,
    proc_pid_ticks: (u32, u64),
    deadline: Instant,
) -> Option<OwnerSnapshot> {
    let (pid, ticks) = proc_pid_ticks;
    if pid == 0 || ticks == 0 {
        return None;
    }
    let info = proof_get(http, "/api/info", deadline).await?;
    let version = info["version"].as_str()?;
    if parse_version(version).ok()? != CAPTURE_VERSION {
        return None;
    }
    let server_pid = u32::try_from(info["pid"].as_u64()?).ok()?;
    // PID обязан совпасть с нашим процессом: вид чужого сервера на общей базе
    // доказательством не считается, а процесс без тиков старта не доказуем.
    if server_pid != pid {
        return None;
    }
    let active = proof_get(http, "/api/session/active", deadline).await?;
    let data = active.get("data")?.as_object()?;
    Some(OwnerSnapshot {
        server_pid,
        ticks,
        epoch: format!("{server_pid}:{ticks}"),
        idle: !data.contains_key(session),
    })
}

/// Сессия обязана принадлежать этой паре сервера и каталога запуска: читается
/// запись самой сессии, а не выводится из очереди ввода.
async fn session_belongs(http: &Http, session: &str, workdir: &Path, deadline: Instant) -> bool {
    let Some(stored) = proof_get(http, &format!("/api/session/{session}"), deadline).await else {
        return false;
    };
    if stored.pointer("/data/id").and_then(Value::as_str) != Some(session) {
        return false;
    }
    // Каталог — только `location.directory` настоящей записи сессии: запасного
    // поля нет, догадок о форме нет.
    stored
        .pointer("/data/location/directory")
        .and_then(Value::as_str)
        .is_some_and(|directory| Path::new(directory) == workdir)
}

async fn inbox_empty(http: &Http, session: &str, deadline: Instant) -> bool {
    let Some(reply) = proof_get(http, &format!("/api/session/{session}/inbox"), deadline).await
    else {
        return false;
    };
    reply
        .get("data")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
}

/// Фоновый захват после завершённого хода: эпоха и простаивание проверяются по
/// обе стороны стабильного чтения, а не выводятся из одного снимка.
async fn run_capture(
    http: Http,
    session: String,
    pending: SettledPending,
    proc_pid_ticks: (u32, u64),
    model_changed: bool,
    deadline: Instant,
) -> Option<SettledEvidence> {
    if model_changed {
        return None;
    }
    let first = owner_snapshot(&http, &session, proc_pid_ticks, deadline).await?;
    if !first.idle || first.epoch != pending.epoch || first.server_pid != pending.server_pid {
        return None;
    }
    if !session_belongs(&http, &session, &pending.workdir, deadline).await {
        return None;
    }
    if !inbox_empty(&http, &session, deadline).await {
        return None;
    }
    let live = LiveServer {
        session_id: session.clone(),
        cli_version: CliVersion::Verified("2.4.6".into()),
        server_epoch: first.epoch.clone(),
        generation: pending.generation,
    };
    let request = SettledCaptureRequest {
        http: &http,
        session_id: &session,
        transmission: &pending.transmission,
        body: &pending.body,
        outcome: TransmissionOutcome::Accepted,
        generation: pending.generation,
        execution_id: pending.execution_id,
        cwd_digest: pending.cwd_digest,
        store_digest: pending.store_digest,
        server_pid: pending.server_pid,
        server_start_ticks: pending.server_start_ticks,
        at_transmit: live.clone(),
        now: live,
        idle_proof: OwnerIdleProof {
            session_id: session.clone(),
            server_epoch: first.epoch.clone(),
            generation: pending.generation,
            idle: true,
        },
        pre_turn: pending.pre_turn,
        model_changed: false,
        deadline,
        budgets: super::reconcile::prefix::HistoryBudgets::default(),
        page_size: SETTLED_PAGE_SIZE,
    };
    let evidence = capture_settled_evidence(&request).await.ok()?;
    let second = owner_snapshot(&http, &session, proc_pid_ticks, deadline).await?;
    if !second.idle || second.epoch != pending.epoch {
        return None;
    }
    if !session_belongs(&http, &session, &pending.workdir, deadline).await {
        return None;
    }
    if !inbox_empty(&http, &session, deadline).await {
        return None;
    }
    if evidence.execution_id != pending.execution_id
        || evidence.generation != pending.generation
        || evidence.server_pid != pending.server_pid
        || evidence.server_start_ticks != pending.server_start_ticks
        || evidence.cwd_digest != pending.cwd_digest
        || evidence.store_digest != pending.store_digest
        || evidence.command_id != pending.transmission.command_id
        || evidence.attempt != pending.transmission.attempt
    {
        return None;
    }
    Some(evidence)
}

/// Единое разовое доказательство для публикации поздней точки разреза.
/// Единицы жёсткие: переданное представление — `user_text_digest`, SHA-256
/// байтов именно обычного текста; `body_digest` (сериализованное тело запроса)
/// в манифест не попадает. Границы — связанные с идентификаторами источника
/// дайджесты префиксов и их счётчики нативных записей.
pub(super) fn late_evidence_of(
    evidence: &SettledEvidence,
) -> Option<crate::adapter::LateSettledEvidence> {
    if evidence.version != CAPTURE_VERSION
        || evidence.server_pid == 0
        || evidence.server_start_ticks == 0
    {
        return None;
    }
    Some(crate::adapter::LateSettledEvidence {
        harness: crate::native_checkpoint::NativeCheckpointHarness::OpenCode,
        execution_id: evidence.execution_id,
        generation: evidence.generation,
        command_id: evidence.command_id,
        attempt: evidence.attempt,
        native_session_id: evidence.session_id.clone(),
        pid: evidence.server_pid,
        start_ticks: evidence.server_start_ticks,
        store_sha256: evidence.store_digest,
        cwd_sha256: evidence.cwd_digest,
        transmitted_sha256: evidence.user_text_digest,
        anchor_sha256: Sha256::digest(evidence.anchor_message_id.as_bytes()).into(),
        before_sha256: evidence.before_digest,
        before_count: evidence.before_count as u64,
        through_sha256: evidence.through_digest,
        through_count: evidence.through_count as u64,
        fresh: evidence.fresh_empty,
    })
}

impl super::OpenCodeAdapter {
    /// Снять всё состояние захвата: ожидающий ход, готовое доказательство и
    /// фоновую задачу. Уход задачи по `Drop` снимает само задание. Удержанные
    /// события конца хода при этом выходят обычным путём без доказательства:
    /// `RunFinished` не теряется ни при каком отзыве захвата.
    pub(super) fn clear_settled(&mut self) {
        self.settled_pending = None;
        self.settled_ready = None;
        self.settled_ready_bindings = None;
        self.settled_task = None;
        self.flush_settled_finish();
        self.settled_older = 0;
    }

    /// Вставить удержанные события ровно на границу «старые — новые»: события
    /// до отметки конца хода уже могли выйти, оставшиеся стоят первыми, затем
    /// удержанный конец хода, затем всё новое, что легло во время фазы.
    pub(super) fn flush_settled_finish(&mut self) {
        if let Some(held) = self.settled_finish.take() {
            let older = self.settled_older.min(self.events.len());
            let mut newer: std::collections::VecDeque<_> = self.events.drain(older..).collect();
            self.settled_older = 0;
            self.events.extend(held);
            self.events.append(&mut newer);
        }
    }

    /// Доверенный процесс владельца: живой `ServerProcess`, чей PID и тики
    /// подтверждает текущий `/proc`-stat того же процесса (не зомби, не другой
    /// процесс с тем же номером). Закэшированные числа сами доказательством не
    /// считаются. Тестовый двойник существует только под `cfg(test)`.
    pub(super) fn settled_owner_process(&self) -> Option<(u32, u64)> {
        if let Some(proc) = self.proc.as_ref() {
            if proc.pid == 0 || proc.start_ticks == 0 {
                return None;
            }
            let live = crate::containment::stat(proc.pid).ok()?;
            return (!live.zombie
                && live.member.pid == proc.pid
                && live.member.start_ticks == proc.start_ticks)
                .then_some((proc.pid, proc.start_ticks));
        }
        #[cfg(test)]
        let double = self
            .settled_proc_double
            .filter(|(pid, ticks)| *pid != 0 && *ticks != 0);
        #[cfg(not(test))]
        let double: Option<(u32, u64)> = None;
        double
    }

    /// Одно доказательство ровно на одно завершение: второй вызов без нового
    /// хода даёт `None`, а не повтор того же снимка. Привязки из слота сверяются
    /// с текущим живым адаптером целиком: спека, сессия, модель/усилие/режим,
    /// отпечатки каталога и хранилища по текущим путям и живой процесс.
    // Потребитель — будущий вызов сопровождения; до его подключения метод держат тесты.
    #[allow(dead_code)]
    pub(crate) fn take_settled_evidence(&mut self) -> Option<SettledEvidence> {
        let evidence = self.settled_ready.take()?;
        let bindings = self.settled_ready_bindings.take()?;
        let spec = self.spec.as_ref()?;
        let layout = DataLayout::for_execution(&self.cfg, &self.exec_dir);
        let ok = spec.execution_id == bindings.execution_id
            && spec.generation == bindings.generation
            && self.session == bindings.session_id
            && evidence.session_id == bindings.session_id
            && self.model == bindings.model
            && self.effort == bindings.effort
            && self.mode == bindings.mode
            && path_digest(&spec.workdir) == bindings.cwd_digest
            && path_digest(layout.root()) == bindings.store_digest
            && self.settled_owner_process()
                == Some((bindings.server_pid, bindings.server_start_ticks));
        ok.then_some(evidence)
    }

    /// Подготовка до передачи: эпоха владельца, принадлежность сессии, пустая
    /// очередь и авторитетный префикс стабильным чтением. Любой отказ — хода
    /// без доказательства, а не отказ ввода.
    pub(super) async fn prepare_settled(
        &mut self,
        input: &Transmission,
        body: &Value,
    ) -> Option<()> {
        let spec = self.spec.clone()?;
        if spec.execution_id.is_nil()
            || !(1..=i64::MAX as u64).contains(&spec.generation)
            || !super::valid_session_id(&self.session)
        {
            return None;
        }
        let trusted = matches!(&self.version, Some(CliVersion::Verified(label))
            if parse_version(label).is_ok_and(|triple| triple == CAPTURE_VERSION));
        if !trusted {
            return None;
        }
        let http = self.http.clone()?;
        let proc_pid_ticks = self.settled_owner_process()?;
        let deadline = deadline_from_now(SETTLED_PRE_WAIT);
        let owner = owner_snapshot(&http, &self.session, proc_pid_ticks, deadline).await?;
        if !owner.idle {
            return None;
        }
        if !session_belongs(&http, &self.session, &spec.workdir, deadline).await {
            return None;
        }
        if !inbox_empty(&http, &self.session, deadline).await {
            return None;
        }
        let history = read_stable_full_history(
            &http,
            &self.session,
            deadline,
            super::reconcile::prefix::HistoryBudgets::default(),
            SETTLED_PAGE_SIZE,
        )
        .await
        .ok()?;
        if !history.settled() {
            return None;
        }
        let records = history.records();
        let pre_turn = if records.is_empty() {
            PreTurnPrefix::FreshEmpty
        } else {
            let settled_idle = records.last().is_some_and(|record| {
                record.kind == super::reconcile::prefix::RecordKind::Idle
                    && record.idle_outcome == Some(super::reconcile::prefix::IdleOutcome::Succeeded)
            });
            if !settled_idle {
                return None;
            }
            PreTurnPrefix::Settled {
                digest: super::reconcile::prefix::id_bound_digest_of(records),
                count: records.len(),
            }
        };
        let layout = DataLayout::for_execution(&self.cfg, &self.exec_dir);
        self.settled_pending = Some(SettledPending {
            transmission: Transmission {
                command_id: input.command_id,
                attempt: input.attempt,
                text: input.text.clone(),
                files: Vec::new(),
                settings: None,
            },
            body: body.clone(),
            pre_turn,
            epoch: owner.epoch,
            server_pid: owner.server_pid,
            server_start_ticks: owner.ticks,
            execution_id: spec.execution_id,
            generation: spec.generation,
            cwd_digest: path_digest(&spec.workdir),
            store_digest: path_digest(layout.root()),
            workdir: spec.workdir.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            mode: self.mode,
        });
        Some(())
    }

    /// Начать завершающую фазу: задача захвата запущена, а события от `mark`
    /// (уже успешный `RunFinished` и всё после него в этом вызове) уходят в
    /// удержание до разрешения задачи. Несовпадение команды захват роняет, и
    /// события остаются в очереди обычным путём.
    pub(super) fn begin_settled_finish(&mut self, command: Uuid, mark: usize) {
        let matches = self
            .settled_pending
            .as_ref()
            .is_some_and(|pending| pending.transmission.command_id == command);
        if !matches {
            self.clear_settled();
            return;
        }
        let Some(http) = self.http.clone() else {
            self.clear_settled();
            return;
        };
        let Some(proc_pid_ticks) = self.settled_owner_process() else {
            self.clear_settled();
            return;
        };
        let Some(pending) = self.settled_pending.take() else {
            return;
        };
        let model_changed = pending.model != self.model
            || pending.effort != self.effort
            || pending.mode != self.mode;
        let session = self.session.clone();
        let epoch = pending.epoch.clone();
        // Один абсолютный срок на задачу, насос и завершение: фаза не продлевается.
        let deadline = deadline_from_now(self.settled_finish_wait);
        let task = SettledCaptureTask {
            command,
            epoch: epoch.clone(),
            execution_id: pending.execution_id,
            generation: pending.generation,
            session_id: session.clone(),
            cwd_digest: pending.cwd_digest,
            store_digest: pending.store_digest,
            server_pid: pending.server_pid,
            server_start_ticks: pending.server_start_ticks,
            model: pending.model.clone(),
            effort: pending.effort.clone(),
            mode: pending.mode,
            deadline,
            handle: tokio::spawn(run_capture(
                http,
                session,
                pending,
                proc_pid_ticks,
                model_changed,
                deadline,
            )),
        };
        self.settled_task = Some(task);
        let held: Vec<_> = self.events.drain(mark.min(self.events.len())..).collect();
        self.settled_older = self.events.len();
        self.settled_finish = Some(held);
    }

    /// `None` — срок фазы вышел до разрешения задачи: доказательство не принимается.
    pub(super) fn on_settled_capture_done(&mut self, done: Option<SettledCaptureDone>) {
        let task = self.settled_task.take();
        if let Some(done) = done
            && let Some(evidence) = done.evidence
        {
            // Эпоха задачи обязана быть той самой, чей отпечаток несёт доказательство,
            // срок фазы не истёк, а текущие спека, сессия, настройки, каталог,
            // хранилище и живой процесс — теми же, что у задачи.
            let epoch_digest: [u8; 32] = Sha256::digest(done.epoch.as_bytes()).into();
            let layout = DataLayout::for_execution(&self.cfg, &self.exec_dir);
            let spec = self.spec.as_ref();
            let spec_ok = spec.is_some_and(|spec| {
                task.as_ref().is_some_and(|task| {
                    spec.execution_id == task.execution_id && spec.generation == task.generation
                })
            });
            let paths_ok = spec.is_some_and(|spec| {
                task.as_ref().is_some_and(|task| {
                    path_digest(&spec.workdir) == task.cwd_digest
                        && path_digest(layout.root()) == task.store_digest
                })
            });
            let current_ok = task.as_ref().is_some_and(|task| {
                self.session == task.session_id
                    && self.model == task.model
                    && self.effort == task.effort
                    && self.mode == task.mode
                    && self.settled_owner_process()
                        == Some((task.server_pid, task.server_start_ticks))
                    && Instant::now() < task.deadline
            });
            let bindings_ok = task.as_ref().is_some_and(|task| {
                evidence.command_id == done.command
                    && evidence.execution_id == task.execution_id
                    && evidence.generation == task.generation
                    && evidence.session_id == task.session_id
                    && evidence.cwd_digest == task.cwd_digest
                    && evidence.store_digest == task.store_digest
                    && evidence.server_pid == task.server_pid
                    && evidence.server_start_ticks == task.server_start_ticks
            });
            if epoch_digest == evidence.server_epoch_digest
                && spec_ok
                && paths_ok
                && current_ok
                && bindings_ok
                && self.settled_ready.is_none()
                && let Some(task) = task.as_ref()
            {
                self.settled_ready_bindings = Some(SettledBindings {
                    execution_id: task.execution_id,
                    generation: task.generation,
                    session_id: task.session_id.clone(),
                    cwd_digest: task.cwd_digest,
                    store_digest: task.store_digest,
                    server_pid: task.server_pid,
                    server_start_ticks: task.server_start_ticks,
                    model: task.model.clone(),
                    effort: task.effort.clone(),
                    mode: task.mode,
                });
                self.settled_ready = Some(evidence);
            }
        }
        // В любом исходе удержанный конец хода выходит теперь, сразу за готовым
        // слотом доказательства: `next_event` отдаст их в этом порядке.
        self.flush_settled_finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::opencode::events::{RunFailure, RunOutcome, Translated, Translator};
    use crate::adapter::opencode::input::{READ_ONLY_EXIT_NOTE, message_id};
    use crate::adapter::{
        Adapter, AdapterEvent, LocalFile, RunEnd, SettingsChange, StartSpec, SteerOutcome,
        TransmitOutcome,
    };
    use crate::config::OpenCodeConfig;
    use crate::containment::{Containment, TreeContainment};
    use serde_json::json;
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const SESSION: &str = "ses_parent123";
    const EXECUTION: Uuid = Uuid::from_u128(0x5eed_0000_0000_0000_0000_0000_0000_00aa);
    const WORKDIR: &str = "/srv/work-one";
    const SECRET: &str = "settled-secret-text-259";

    #[derive(Default)]
    struct MockState {
        records: Vec<Value>,
        requests: Vec<String>,
        prompt_bodies: Vec<Value>,
        pid_queue: VecDeque<u32>,
        pid: u32,
        active: bool,
        malformed_pages: bool,
        tamper_prefix_on_post: bool,
        fail_info: bool,
        hang_message: bool,
        lock_once_prompt: bool,
        lock_done: bool,
        next_time: u64,
    }

    impl MockState {
        fn new() -> Self {
            Self {
                pid: 4242,
                next_time: 1000,
                ..Self::default()
            }
        }
        fn next_pid(&mut self) -> u32 {
            self.pid_queue.pop_front().unwrap_or(self.pid)
        }
        fn append_turn(&mut self, body: &Value) {
            if self.tamper_prefix_on_post
                && let Some(first) = self.records.first_mut()
            {
                first["text"] = json!("tampered-prefix");
            }
            let base = self.next_time;
            self.next_time += 30;
            let user_id = body["id"].as_str().unwrap_or("msg_x").to_owned();
            let mut user = json!({
                "id": user_id,
                "type": "user",
                "text": body["text"],
                "time": {"created": base},
            });
            if let Some(metadata) = body.get("metadata") {
                user["metadata"] = metadata.clone();
            }
            self.records.push(user);
            self.records.push(json!({
                "id": format!("{user_id}-assistant"),
                "type": "assistant",
                "agent": "synthetic-agent",
                "content": [{"type": "text", "text": "synthetic answer"}],
                "cost": 0.001,
                "finish": "stop",
                "rawFinish": "stop",
                "model": {"id": "synthetic-model", "providerID": "synthetic-provider", "variant": "default"},
                "time": {"created": base + 1, "completed": base + 2},
                "tokens": {"input": 11, "output": 7, "reasoning": 0, "cache": {"read": 0, "write": 0}},
            }));
            self.records.push(json!({
                "id": format!("{user_id}-idle"),
                "type": "idle",
                "outcome": "succeeded",
                "time": {"created": base + 3},
            }));
        }
    }

    struct Mock {
        base: String,
        state: Arc<Mutex<MockState>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Mock {
        fn requests(&self) -> Vec<String> {
            self.state.lock().unwrap().requests.clone()
        }
        fn prompt_posts(&self) -> usize {
            self.requests()
                .iter()
                .filter(|line| line.starts_with("POST ") && line.contains("/prompt"))
                .count()
        }
        fn message_gets(&self) -> usize {
            self.requests()
                .iter()
                .filter(|line| line.starts_with("GET ") && line.contains("/message?"))
                .count()
        }
        fn stop(self) {
            self.task.abort();
        }
    }

    fn page_reply(state: &MockState, query: &str) -> Value {
        if state.malformed_pages {
            return json!({"data": [], "bogus": 1});
        }
        let mut limit = 100usize;
        let mut start = 0usize;
        for pair in query.split('&') {
            if let Some(raw) = pair.strip_prefix("limit=") {
                limit = raw.parse().unwrap_or(100);
            }
            if let Some(raw) = pair.strip_prefix("cursor=c") {
                start = raw.parse().unwrap_or(0);
            }
        }
        let wire: Vec<Value> = state.records.iter().rev().cloned().collect();
        if start >= wire.len() {
            return json!({"data": [], "cursor": {"previous": null, "next": null}});
        }
        let end = (start + limit).min(wire.len());
        json!({
            "data": wire[start..end],
            "cursor": {"previous": format!("c{start}"), "next": format!("c{end}")},
        })
    }

    async fn start_mock() -> Mock {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(MockState::new()));
        let shared = state.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut stream, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => return,
                };
                let state = shared.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    loop {
                        match stream.read(&mut byte).await {
                            Ok(0) | Err(_) => return,
                            Ok(_) => {
                                head.push(byte[0]);
                                if head.ends_with(b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let head_text = String::from_utf8_lossy(&head).into_owned();
                    let first_line = head_text.lines().next().unwrap_or_default().to_owned();
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_owned();
                    let path = parts.next().unwrap_or_default().to_owned();
                    let length: usize = head_text
                        .lines()
                        .find_map(|line| {
                            let lower = line.to_ascii_lowercase();
                            lower
                                .strip_prefix("content-length:")
                                .map(|raw| raw.trim().parse().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    let mut body_bytes = vec![0u8; length];
                    if length > 0 {
                        let _ = stream.read_exact(&mut body_bytes).await;
                    }
                    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
                    // Повисшая страница проверяется до захвата замка: ожидание без
                    // ответа держит соединение, а не блокировку состояния.
                    let hang_message = method == "GET"
                        && path
                            .split('?')
                            .next()
                            .is_some_and(|clean| clean.ends_with("/message"))
                        && state.lock().unwrap().hang_message;
                    if hang_message {
                        std::future::pending::<()>().await;
                    }
                    let (status, reply) = {
                        let mut state = state.lock().unwrap();
                        state.requests.push(first_line);
                        let clean = path.split('?').next().unwrap_or_default().to_owned();
                        let query = path.split('?').nth(1).unwrap_or_default().to_owned();
                        if method == "GET" && clean == "/api/info" && state.fail_info {
                            (500, json!({"_tag": "UnknownError"}))
                        } else if method == "GET" && clean == "/api/info" {
                            let pid = state.next_pid();
                            (200, json!({"version": "2.4.6", "pid": pid}))
                        } else if method == "GET" && clean == "/api/session/active" {
                            let data = if state.active {
                                json!({SESSION: {}})
                            } else {
                                json!({})
                            };
                            (200, json!({"data": data}))
                        } else if method == "GET" && clean.contains("/inbox") {
                            (200, json!({"data": []}))
                        } else if method == "GET" && clean.contains("/message/") {
                            (404, json!({"_tag": "UnknownError"}))
                        } else if method == "GET" && clean.ends_with("/message") {
                            (200, page_reply(&state, &query))
                        } else if method == "GET" && clean == format!("/api/session/{SESSION}") {
                            (
                                200,
                                json!({"data": {"id": SESSION, "location": {"directory": WORKDIR}}}),
                            )
                        } else if method == "POST"
                            && clean.ends_with("/prompt")
                            && state.lock_once_prompt
                            && !state.lock_done
                        {
                            state.lock_done = true;
                            state.prompt_bodies.push(body.clone());
                            (
                                500,
                                json!({"_tag": "UnknownError", "message": "database is locked"}),
                            )
                        } else if method == "POST" && clean.ends_with("/prompt") {
                            state.prompt_bodies.push(body.clone());
                            state.append_turn(&body);
                            (200, json!({"data": {"id": body["id"]}}))
                        } else if method == "POST" && clean.ends_with("/interrupt") {
                            (200, json!({"interrupted": true}))
                        } else if method == "POST" && clean.ends_with("/compact") {
                            (200, json!({"data": {"id": body["id"]}}))
                        } else {
                            (404, json!({"_tag": "UnknownError"}))
                        }
                    };
                    let text = reply.to_string();
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{text}",
                        text.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Mock { base, state, task }
    }

    fn seeded_turn(command: Uuid, text: &str, base: u64) -> Vec<Value> {
        let mut state = MockState::new();
        state.next_time = base;
        state.append_turn(&json!({
            "id": message_id(command),
            "text": text,
            "metadata": {"canterlot_command": command.to_string()},
        }));
        state.records
    }

    async fn bench(enabled: bool) -> (Mock, super::super::OpenCodeAdapter) {
        let mock = start_mock().await;
        let http = Http::new(mock.base.clone(), "password".into())
            .await
            .unwrap();
        let cfg = OpenCodeConfig::default();
        let mut adapter = super::super::OpenCodeAdapter::new(
            cfg,
            PathBuf::from("/tmp/fake-data/executions/one"),
            Duration::from_secs(10),
        );
        adapter.session = SESSION.into();
        adapter.http = Some(http);
        adapter.version = Some(CliVersion::Verified("2.4.6".into()));
        adapter.model = "fake/fake-1".into();
        adapter.effort = "high".into();
        adapter.mode = PermissionMode::Bypass;
        adapter.spec = Some(StartSpec {
            execution_id: EXECUTION,
            generation: 7,
            workdir: PathBuf::from(WORKDIR),
            native_conversation_id: Some(SESSION.into()),
            profile: "opencode".into(),
            model: "fake/fake-1".into(),
            effort: "high".into(),
            permission_mode: "bypass".into(),
            instructions: super::super::owner_instructions(),
            isolate_mcp: false,
            prompt_suggestions: false,
            inline_suggestion_revision: 0,
            disable_claude_auto_memory: false,
            fork: None,
        });
        adapter.translator = Some(Translator::new(SESSION, HashMap::new()));
        adapter.db_lock_delays = vec![Duration::from_millis(1)];
        adapter.settled_enabled = enabled;
        adapter.settled_proc_double = Some((4242, 777));
        adapter.settled_finish_wait = Duration::from_millis(500);
        (mock, adapter)
    }

    fn tx(command: Uuid, text: &str) -> Transmission {
        Transmission {
            command_id: command,
            attempt: 1,
            text: text.to_owned(),
            files: Vec::new(),
            settings: None,
        }
    }

    async fn transmit(
        adapter: &mut super::super::OpenCodeAdapter,
        input: &Transmission,
    ) -> TransmitOutcome {
        let group = TreeContainment::new().unwrap();
        adapter.transmit_inner(input, &group).await
    }

    /// События только через настоящий `next_event`: возврат `RunFinished` обязан
    /// совпадать с готовностью доказательства, без ручного дожима между ними.
    async fn collect_until_finished(
        adapter: &mut super::super::OpenCodeAdapter,
    ) -> Vec<AdapterEvent> {
        let mut out = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(10), adapter.next_event())
                .await
                .expect("adapter event");
            let done = matches!(event, AdapterEvent::RunFinished { .. });
            out.push(event);
            if done {
                return out;
            }
        }
    }

    async fn finish(
        adapter: &mut super::super::OpenCodeAdapter,
        outcome: RunOutcome,
    ) -> Vec<AdapterEvent> {
        adapter.on_run_ended(outcome);
        collect_until_finished(adapter).await
    }

    fn assert_finished(events: &[AdapterEvent], command: Uuid, end: RunEnd) {
        assert!(
            events.iter().any(|event| matches!(
                event,
                AdapterEvent::RunFinished { input_command_id, end: actual, .. }
                    if *input_command_id == command && *actual == end
            )),
            "no RunFinished({end:?}) in {events:?}"
        );
    }

    #[tokio::test]
    async fn fresh_then_repeated_turn_captures_through_run_finished() {
        let (mock, mut adapter) = bench(true).await;
        let cmd1 = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0001);
        let first = tx(cmd1, SECRET);
        assert!(matches!(
            transmit(&mut adapter, &first).await,
            TransmitOutcome::Accepted(_)
        ));
        assert!(adapter.settled_pending.is_some());
        // До `RunFinished` доказательства нет: приём хода границей не является.
        assert!(adapter.take_settled_evidence().is_none());
        let events = finish(&mut adapter, RunOutcome::Succeeded).await;
        assert_finished(&events, cmd1, RunEnd::Completed);
        // Доказательство готово ровно в момент возврата `RunFinished` из
        // `next_event`: никакого дожима между событием и `take` не было.
        let evidence = adapter.take_settled_evidence().expect("evidence");
        assert!(adapter.take_settled_evidence().is_none(), "one take only");
        assert_eq!(evidence.execution_id, EXECUTION);
        assert_eq!(evidence.generation, 7);
        assert_eq!(evidence.command_id, cmd1);
        assert_eq!(evidence.attempt, 1);
        assert_eq!(evidence.version, (2, 4, 6));
        assert_eq!(evidence.server_pid, 4242);
        assert_eq!(evidence.server_start_ticks, 777);
        assert_eq!(evidence.session_id, SESSION);
        assert_eq!(evidence.anchor_message_id, message_id(cmd1));
        assert_eq!(evidence.cwd_digest, path_digest(Path::new(WORKDIR)));
        let layout = DataLayout::for_execution(&OpenCodeConfig::default(), &adapter.exec_dir);
        assert_eq!(evidence.store_digest, path_digest(layout.root()));
        // Единое доказательство: переданное — дайджест текста, не тела запроса.
        let late = late_evidence_of(&evidence).expect("version and process are bound");
        assert_eq!(late.harness.code(), "opencode");
        assert_eq!(late.command_id, cmd1);
        assert_eq!(late.attempt, 1);
        assert_eq!(late.native_session_id, SESSION);
        assert_eq!(late.pid, 4242);
        assert_eq!(late.start_ticks, 777);
        assert_eq!(late.transmitted_sha256, evidence.user_text_digest);
        let secret_digest: [u8; 32] = Sha256::digest(SECRET.as_bytes()).into();
        assert_eq!(late.transmitted_sha256, secret_digest);
        assert_ne!(late.transmitted_sha256, evidence.body_digest);
        assert_eq!(late.store_sha256, evidence.store_digest);
        assert_eq!(late.cwd_sha256, evidence.cwd_digest);
        assert_eq!(late.before_count, 0);
        assert_eq!(late.through_count, 3);
        let anchor_digest: [u8; 32] = Sha256::digest(evidence.anchor_message_id.as_bytes()).into();
        assert_eq!(late.anchor_sha256, anchor_digest);
        assert!(late.fresh);
        assert!(!format!("{late:?}").contains(SECRET));
        assert!(evidence.fresh_empty);
        assert_eq!(evidence.before_count, 0);
        assert_eq!(evidence.through_count, 3);
        assert_eq!(evidence.suffix_count, 2);
        let debug = format!("{evidence:?}");
        assert!(!debug.contains(SECRET), "{debug}");
        assert_eq!(mock.prompt_posts(), 1);
        // Следом за `RunFinished` идёт обычный `AwaitingInput` в том же потоке.
        let after = tokio::time::timeout(Duration::from_secs(5), adapter.next_event())
            .await
            .expect("awaiting input event");
        assert!(
            matches!(
                after,
                AdapterEvent::Phase {
                    phase: crate::adapter::Phase::AwaitingInput,
                    ..
                }
            ),
            "{after:?}"
        );

        let cmd2 = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0002);
        let second = tx(cmd2, "second text");
        assert!(matches!(
            transmit(&mut adapter, &second).await,
            TransmitOutcome::Accepted(_)
        ));
        let events = finish(&mut adapter, RunOutcome::Succeeded).await;
        assert_finished(&events, cmd2, RunEnd::Completed);

        let evidence2 = adapter.take_settled_evidence().expect("second evidence");
        assert!(!evidence2.fresh_empty);
        assert_eq!(evidence2.before_count, 3);
        assert_eq!(evidence2.before_digest, evidence.through_digest);
        assert_eq!(evidence2.through_count, 6);
        assert_eq!(evidence2.anchor_message_id, message_id(cmd2));
        assert_eq!(mock.prompt_posts(), 2);
        mock.stop();
    }

    #[tokio::test]
    async fn disabled_path_makes_no_extra_requests() {
        let (mock, mut adapter) = bench(false).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0010);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        let events = finish(&mut adapter, RunOutcome::Succeeded).await;
        assert_finished(&events, command, RunEnd::Completed);
        assert!(adapter.settled_pending.is_none());
        assert!(adapter.take_settled_evidence().is_none());
        assert_eq!(mock.requests().len(), 1, "{:?}", mock.requests());
        assert_eq!(mock.message_gets(), 0);
        mock.stop();
    }

    #[tokio::test]
    async fn ineligible_inputs_are_sent_ordinarily_without_capture() {
        // Настройки в вводе.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0020);
        let mut with_settings = tx(command, SECRET);
        with_settings.settings = Some(SettingsChange {
            model: Some("fake/fake-1".into()),
            ..SettingsChange::default()
        });
        assert!(matches!(
            transmit(&mut adapter, &with_settings).await,
            TransmitOutcome::Accepted(_)
        ));
        assert!(adapter.settled_pending.is_none());
        assert_eq!(mock.message_gets(), 0);
        let events = finish(&mut adapter, RunOutcome::Succeeded).await;
        assert_finished(&events, command, RunEnd::Completed);
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();

        // Файл в вводе.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0021);
        let mut with_file = tx(command, SECRET);
        with_file.files = vec![LocalFile {
            path: PathBuf::from("/data/file.bin"),
            name: "file.bin".into(),
            mime: "application/octet-stream".into(),
            size: 1,
            image: false,
        }];
        assert!(matches!(
            transmit(&mut adapter, &with_file).await,
            TransmitOutcome::Accepted(_)
        ));
        assert!(adapter.settled_pending.is_none());
        assert_eq!(mock.message_gets(), 0);
        finish(&mut adapter, RunOutcome::Succeeded).await;
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();

        // Записка после `read_only`: тело преобразовано, захвата нет.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0022);
        adapter.exit_note = true;
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        assert!(adapter.settled_pending.is_none());
        let bodies = mock.state.lock().unwrap().prompt_bodies.clone();
        assert!(
            bodies[0]["text"]
                .as_str()
                .is_some_and(|text| text.starts_with(READ_ONLY_EXIT_NOTE)),
            "{bodies:?}"
        );
        finish(&mut adapter, RunOutcome::Succeeded).await;
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();

        // Повторная передача (attempt 2) — не первый принятый ход.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0023);
        let mut retry = tx(command, SECRET);
        retry.attempt = 2;
        assert!(matches!(
            transmit(&mut adapter, &retry).await,
            TransmitOutcome::Accepted(_)
        ));
        assert!(adapter.settled_pending.is_none());
        finish(&mut adapter, RunOutcome::Succeeded).await;
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();

        // Чужая версия и нулевое поколение: ни чтений, ни доказательства.
        let (mock, mut adapter) = bench(true).await;
        adapter.version = Some(CliVersion::Verified("2.4.1".into()));
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0024);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        assert_eq!(mock.message_gets(), 0);
        assert!(adapter.settled_pending.is_none());
        mock.stop();

        let (mock, mut adapter) = bench(true).await;
        adapter.spec.as_mut().unwrap().generation = 0;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0025);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        assert_eq!(mock.message_gets(), 0);
        assert!(adapter.settled_pending.is_none());
        mock.stop();
    }

    #[tokio::test]
    async fn capture_negatives_drop_evidence_but_keep_run_finished() {
        // A → B → A: смена процесса между передачей и захватом, даже с возвратом.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0030);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        mock.state.lock().unwrap().pid_queue = [9999, 4242].into();
        let events = finish(&mut adapter, RunOutcome::Succeeded).await;
        assert_finished(&events, command, RunEnd::Completed);

        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();

        // Владелец не простаивает на момент захвата.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0031);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        mock.state.lock().unwrap().active = true;
        finish(&mut adapter, RunOutcome::Succeeded).await;

        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();

        // Поздний ход после завершения: история уже не та, что устоялась.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0032);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        // Завершение запущено (фаза удерживает `RunFinished`), поздний ход
        // появляется раньше первого чтения захвата.
        adapter.on_run_ended(RunOutcome::Succeeded);
        {
            let mut state = mock.state.lock().unwrap();
            state.append_turn(&json!({
                "id": "msg_late", "text": "late text",
                "metadata": {"canterlot_command": "late-command"},
            }));
        }
        let events = collect_until_finished(&mut adapter).await;
        assert_finished(&events, command, RunEnd::Completed);
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();

        // Префикс изменился между чтением до передачи и захватом.
        let (mock, mut adapter) = bench(true).await;
        let old = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0033);
        mock.state.lock().unwrap().records = seeded_turn(old, "earlier text", 500);
        mock.state.lock().unwrap().tamper_prefix_on_post = true;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0034);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        let events = finish(&mut adapter, RunOutcome::Succeeded).await;
        assert_finished(&events, command, RunEnd::Completed);

        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();

        // Модель сменилась между передачей и концом хода.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0035);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        adapter.model = "fake/other".into();
        finish(&mut adapter, RunOutcome::Succeeded).await;

        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();

        // Прерванный ход обычным путём, без доказательства.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0036);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        let events = finish(&mut adapter, RunOutcome::Interrupted).await;
        assert_finished(&events, command, RunEnd::Interrupted);
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();
    }

    #[tokio::test]
    async fn mixed_turns_and_resets_clear_capture_state() {
        // Steer во время захваченного хода.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0040);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        let steer_cmd = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0041);
        assert!(matches!(
            adapter.steer(&tx(steer_cmd, "steered")).await,
            SteerOutcome::Accepted(_)
        ));
        assert!(adapter.settled_pending.is_none());
        finish(&mut adapter, RunOutcome::Succeeded).await;

        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();

        // Продолжение после замка базы.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0042);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        assert!(adapter.settled_pending.is_some());
        adapter.schedule_db_resume(command, RunFailure::from_error(None));
        assert!(adapter.settled_pending.is_none());
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();

        // Сжатие при живом ходе: попытка снимает захват.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0043);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        let compact_cmd = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0044);
        let _ = adapter.compact(compact_cmd).await;
        assert!(adapter.settled_pending.is_none());
        mock.stop();

        // Выход процесса снимает всё, включая задачу.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0045);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        adapter.finish_exit(None);
        assert!(adapter.settled_pending.is_none());
        assert!(adapter.settled_task.is_none());
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();
    }

    #[tokio::test]
    async fn malformed_pre_history_never_resends_input() {
        let (mock, mut adapter) = bench(true).await;
        mock.state.lock().unwrap().malformed_pages = true;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0050);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        assert_eq!(mock.prompt_posts(), 1);
        assert!(adapter.settled_pending.is_none());
        // Страницы остаются битыми и на захвате: диагностики нет, ход обычный.
        let events = finish(&mut adapter, RunOutcome::Succeeded).await;
        assert_finished(&events, command, RunEnd::Completed);
        assert!(adapter.take_settled_evidence().is_none());
        assert_eq!(mock.prompt_posts(), 1);
        mock.stop();
    }

    #[tokio::test]
    async fn failed_idle_prefix_is_not_a_settled_pre_turn() {
        let (mock, mut adapter) = bench(true).await;
        let old = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0060);
        let mut records = seeded_turn(old, "earlier text", 500);
        records[2] = json!({
            "id": records[2]["id"].clone(),
            "type": "idle",
            "outcome": "failed",
            "error": {"kind": "synthetic"},
            "time": {"created": 503},
        });
        mock.state.lock().unwrap().records = records;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0061);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        assert!(adapter.settled_pending.is_none());
        finish(&mut adapter, RunOutcome::Succeeded).await;
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();
    }

    #[tokio::test]
    async fn finishing_deadline_and_failed_owner_read_flush_without_evidence() {
        // Страницы висят дольше завершающей фазы: фаза снята по сроку, ход обычный.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0070);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        mock.state.lock().unwrap().hang_message = true;
        adapter.settled_finish_wait = Duration::from_millis(300);
        let events = finish(&mut adapter, RunOutcome::Succeeded).await;
        assert_finished(&events, command, RunEnd::Completed);
        assert!(adapter.take_settled_evidence().is_none());
        assert_eq!(mock.prompt_posts(), 1);
        mock.stop();

        // `/api/info` отказывает на стороне capture: доказательства нет, ход цел.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0071);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        mock.state.lock().unwrap().fail_info = true;
        let events = finish(&mut adapter, RunOutcome::Succeeded).await;
        assert_finished(&events, command, RunEnd::Completed);
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();
    }

    #[tokio::test]
    async fn interrupt_and_exit_during_finishing_flush_held_run_finished() {
        // Прерывание посреди фазы: задача снята, удержанный итог выходит обычным.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0080);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        mock.state.lock().unwrap().hang_message = true;
        adapter.on_run_ended(RunOutcome::Succeeded);
        assert!(matches!(
            adapter.interrupt().await,
            crate::adapter::InterruptOutcome::Acknowledged
        ));
        let events = collect_until_finished(&mut adapter).await;
        assert_finished(&events, command, RunEnd::Completed);
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();

        // Смерть процесса посреди фазы: итог раньше `ProcessExited`, без доказательства.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0081);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        adapter.on_run_ended(RunOutcome::Succeeded);
        adapter.finish_exit(None);
        let events = collect_until_finished(&mut adapter).await;
        assert_finished(&events, command, RunEnd::Completed);
        let mut saw_exit = false;
        for _ in 0..5 {
            let event = tokio::time::timeout(Duration::from_secs(5), adapter.next_event())
                .await
                .expect("process exited event");
            if matches!(event, AdapterEvent::ProcessExited { .. }) {
                saw_exit = true;
                break;
            }
        }
        assert!(saw_exit, "no ProcessExited after held RunFinished");
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();
    }

    #[tokio::test]
    async fn lock_retry_invalidates_evidence_but_sends_ordinarily() {
        let (mock, mut adapter) = bench(true).await;
        mock.state.lock().unwrap().lock_once_prompt = true;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0090);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        // Тот же повтор на замке, что и у обычного пути, но доказательство снято.
        assert_eq!(mock.prompt_posts(), 2);
        assert!(adapter.settled_pending.is_none());
        let events = finish(&mut adapter, RunOutcome::Succeeded).await;
        assert_finished(&events, command, RunEnd::Completed);
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();
    }

    #[tokio::test]
    async fn absent_or_mismatched_owner_process_fails_closed() {
        // Нет процесса и нет двойника: ни чтений истории, ни доказательства.
        let (mock, mut adapter) = bench(true).await;
        adapter.settled_proc_double = None;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0091);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        assert_eq!(mock.message_gets(), 0);
        assert_eq!(mock.prompt_posts(), 1);
        assert!(adapter.settled_pending.is_none());
        let events = finish(&mut adapter, RunOutcome::Succeeded).await;
        assert_finished(&events, command, RunEnd::Completed);
        assert!(adapter.take_settled_evidence().is_none());
        mock.stop();

        // Нулевые тики старта доказательством не считаются.
        let (mock, mut adapter) = bench(true).await;
        adapter.settled_proc_double = Some((4242, 0));
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0092);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        assert!(adapter.settled_pending.is_none());
        assert_eq!(mock.message_gets(), 0);
        mock.stop();

        // Чужой PID на `/api/info`: вид не того сервера доказательством не является.
        let (mock, mut adapter) = bench(true).await;
        adapter.settled_proc_double = Some((9999, 777));
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_0093);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        assert!(adapter.settled_pending.is_none());
        assert_eq!(mock.message_gets(), 0);
        assert_eq!(mock.prompt_posts(), 1);
        mock.stop();
    }

    fn future_instant() -> Instant {
        deadline_from_now(Duration::from_secs(60))
    }

    fn past_instant() -> Instant {
        future_instant() - Duration::from_secs(61)
    }

    fn manual_task(command: Uuid, deadline: Instant) -> SettledCaptureTask {
        SettledCaptureTask {
            command,
            epoch: "4242:777".into(),
            execution_id: EXECUTION,
            generation: 7,
            session_id: SESSION.into(),
            cwd_digest: path_digest(Path::new(WORKDIR)),
            store_digest: path_digest(
                DataLayout::for_execution(
                    &OpenCodeConfig::default(),
                    &PathBuf::from("/tmp/fake-data/executions/one"),
                )
                .root(),
            ),
            server_pid: 4242,
            server_start_ticks: 777,
            model: "fake/fake-1".into(),
            effort: "high".into(),
            mode: PermissionMode::Bypass,
            deadline,
            handle: tokio::spawn(async { None }),
        }
    }

    #[tokio::test]
    async fn settled_branch_uses_absolute_deadline() {
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_00a0);
        // Висящая задача и истёкший срок: `None` сразу, ожидания нет.
        let mut hanging = Some(manual_task(command, future_instant()));
        hanging.as_mut().unwrap().handle =
            tokio::spawn(async { std::future::pending::<Option<SettledEvidence>>().await });
        let past = past_instant();
        assert!(
            settled_branch(&mut hanging, Some(past)).await.is_none(),
            "expired branch must time out"
        );
        hanging.as_ref().unwrap().handle.abort();
        // Завершившаяся задача в сроке: итог доходит.
        let mut done = Some(manual_task(command, future_instant()));
        let resolved = settled_branch(&mut done, Some(deadline_from_now(Duration::from_secs(5))))
            .await
            .expect("branch result");
        assert_eq!(resolved.command, command);
        assert!(resolved.evidence.is_none());
    }

    #[tokio::test]
    async fn expired_completion_is_flushed_without_proof() {
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_00a1);
        let finished = AdapterEvent::RunFinished {
            input_command_id: command,
            usage: Vec::new(),
            context_tokens: 0,
            context_window_tokens: 0,
            end: RunEnd::Completed,
            error_category: None,
        };
        adapter.settled_finish = Some(vec![finished]);
        adapter.settled_task = Some(manual_task(command, past_instant()));
        let layout = DataLayout::for_execution(&OpenCodeConfig::default(), &adapter.exec_dir);
        let evidence = SettledEvidence {
            session_id: SESSION.into(),
            execution_id: EXECUTION,
            command_id: command,
            attempt: 1,
            generation: 7,
            version: (2, 4, 6),
            server_pid: 4242,
            server_start_ticks: 777,
            cwd_digest: path_digest(Path::new(WORKDIR)),
            store_digest: path_digest(layout.root()),
            server_epoch_digest: Sha256::digest(b"4242:777").into(),
            anchor_message_id: message_id(command),
            user_text_digest: [0; 32],
            body_digest: [0; 32],
            fresh_empty: true,
            before_digest: [0; 32],
            before_count: 0,
            through_digest: [0; 32],
            through_count: 3,
            suffix_count: 2,
        };
        adapter.on_settled_capture_done(Some(SettledCaptureDone {
            command,
            epoch: "4242:777".into(),
            evidence: Some(evidence),
        }));
        assert!(
            adapter.take_settled_evidence().is_none(),
            "expired proof dropped"
        );
        assert!(
            matches!(
                adapter.events.front(),
                Some(AdapterEvent::RunFinished { .. })
            ),
            "held finish flushed first: {:?}",
            adapter.events
        );
        mock.stop();
    }

    #[tokio::test]
    async fn newer_queued_event_never_overtakes_held_finish() {
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_00a2);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        adapter.on_run_ended(RunOutcome::Succeeded);
        // Событие вне очереди фазы легло в очередь раньше разрешения захвата.
        adapter.diagnostic("test_marker", false);
        let events = collect_until_finished(&mut adapter).await;
        assert_finished(&events, command, RunEnd::Completed);
        assert!(
            adapter.take_settled_evidence().is_some(),
            "unrelated queued event does not abandon proof"
        );
        let mut kinds = Vec::new();
        for _ in 0..3 {
            let event = tokio::time::timeout(Duration::from_secs(5), adapter.next_event())
                .await
                .expect("queued event");
            kinds.push(match event {
                AdapterEvent::Phase {
                    phase: crate::adapter::Phase::AwaitingInput,
                    ..
                } => "awaiting",
                AdapterEvent::Diagnostic { kind, .. } => kind,
                _ => "other",
            });
            if kinds.len() == 2 {
                break;
            }
        }
        assert_eq!(kinds, ["awaiting", "test_marker"], "held events stay first");
        mock.stop();
    }

    #[tokio::test]
    async fn foreign_run_start_during_finishing_abandons_proof_in_order() {
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_00a3);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        adapter.on_run_ended(RunOutcome::Succeeded);
        adapter.on_translated(Translated::RunStarted);
        let events = collect_until_finished(&mut adapter).await;
        assert_finished(&events, command, RunEnd::Completed);
        assert!(
            adapter.take_settled_evidence().is_none(),
            "foreign run abandons proof"
        );
        // Удержанный конец хода раньше событий нового прогона.
        let mut seen = Vec::new();
        for _ in 0..6 {
            if adapter.events.front().is_none() {
                break;
            }
            let event = tokio::time::timeout(Duration::from_secs(5), adapter.next_event())
                .await
                .expect("post-finish event");
            seen.push(match event {
                AdapterEvent::Phase {
                    phase: crate::adapter::Phase::AwaitingInput,
                    ..
                } => "awaiting",
                AdapterEvent::RunAdopted { .. } => "adopted",
                _ => "other",
            });
            if seen.last() == Some(&"adopted") {
                break;
            }
        }
        let awaiting = seen.iter().position(|kind| *kind == "awaiting");
        let adopted = seen.iter().position(|kind| *kind == "adopted");
        assert!(
            awaiting.is_some() && adopted.is_some_and(|at| awaiting.unwrap() < at),
            "held finish before foreign run events: {seen:?}"
        );
        mock.stop();
    }

    #[tokio::test]
    async fn settings_or_cwd_change_after_capture_invalidates_take() {
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_00a4);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        let events = finish(&mut adapter, RunOutcome::Succeeded).await;
        assert_finished(&events, command, RunEnd::Completed);
        adapter.model = "fake/other".into();
        assert!(
            adapter.take_settled_evidence().is_none(),
            "model changed since capture"
        );
        mock.stop();

        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_00a5);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        let events = finish(&mut adapter, RunOutcome::Succeeded).await;
        assert_finished(&events, command, RunEnd::Completed);
        adapter.spec.as_mut().unwrap().workdir = PathBuf::from("/srv/other-place");
        assert!(
            adapter.take_settled_evidence().is_none(),
            "cwd changed since capture"
        );
        mock.stop();
    }

    #[tokio::test]
    async fn live_owner_process_must_match_procfs() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-server");
        std::fs::write(&script, "#!/bin/sh\nexec tail -f /dev/null\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let group = TreeContainment::new().unwrap();
        let proc = super::super::process::ServerProcess::spawn(&script, dir.path(), &[], &group)
            .await
            .unwrap();
        let (pid, ticks) = (proc.pid, proc.start_ticks);
        assert!(
            pid != 0 && ticks != 0,
            "live stat ticks required: {pid}:{ticks}"
        );
        let (mock, mut adapter) = bench(true).await;
        adapter.settled_proc_double = None;
        adapter.proc = Some(proc);
        assert_eq!(adapter.settled_owner_process(), Some((pid, ticks)));
        adapter.proc.as_mut().unwrap().start_ticks = ticks + 1;
        assert_eq!(
            adapter.settled_owner_process(),
            None,
            "stale cached ticks rejected"
        );
        adapter.proc.as_mut().unwrap().start_ticks = ticks;
        {
            let proc = adapter.proc.as_mut().unwrap();
            proc.signal(rustix::process::Signal::TERM);
        }
        let mut proc = adapter.proc.take().unwrap();
        let _ = proc.wait().await;
        adapter.proc = Some(proc);
        assert_eq!(
            adapter.settled_owner_process(),
            None,
            "dead process rejected"
        );
        drop(adapter.proc.take());
        let _ = group.terminate(Duration::from_secs(1)).await;
        drop(dir);
        mock.stop();
    }

    /// Порядок через настоящий `next_event`: маркер до отметки конца хода,
    /// затем единственный `RunFinished` (доказательство берётся в этот момент),
    /// `AwaitingInput` и маркер, легший в очередь во время фазы.
    async fn drain_marked(
        adapter: &mut super::super::OpenCodeAdapter,
    ) -> (Vec<&'static str>, Option<SettledEvidence>, usize) {
        let mut labels = Vec::new();
        let mut taken = None;
        let mut finishes = 0usize;
        for _ in 0..16 {
            let event = tokio::time::timeout(Duration::from_secs(5), adapter.next_event())
                .await
                .expect("marked event");
            let label = match event {
                AdapterEvent::Diagnostic { kind, .. } => kind,
                AdapterEvent::Phase {
                    phase: crate::adapter::Phase::AwaitingInput,
                    ..
                } => "awaiting",
                AdapterEvent::RunFinished { .. } => {
                    finishes += 1;
                    taken = adapter.take_settled_evidence();
                    "finished"
                }
                _ => "other",
            };
            labels.push(label);
            if label == "newer_marker" {
                break;
            }
        }
        (labels, taken, finishes)
    }

    fn assert_marked_order(labels: &[&'static str]) {
        let position = |want: &str| {
            labels
                .iter()
                .position(|label| *label == want)
                .unwrap_or_else(|| panic!("{want} missing in {labels:?}"))
        };
        assert!(
            position("earlier_marker") < position("finished")
                && position("finished") < position("awaiting")
                && position("awaiting") < position("newer_marker"),
            "order violated: {labels:?}"
        );
    }

    #[tokio::test]
    async fn earlier_and_newer_events_keep_order_around_held_finish() {
        // Успех: доказательство ровно на `RunFinished`, порядок полный.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_00b0);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        adapter.diagnostic("earlier_marker", false);
        adapter.on_run_ended(RunOutcome::Succeeded);
        adapter.diagnostic("newer_marker", false);
        let (labels, taken, finishes) = drain_marked(&mut adapter).await;
        assert_marked_order(&labels);
        assert_eq!(finishes, 1);
        assert!(taken.is_some(), "evidence at RunFinished: {labels:?}");
        assert!(adapter.take_settled_evidence().is_none(), "one-shot only");
        mock.stop();

        // Отказ захвата: тот же порядок, доказательства нет.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_00b1);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        adapter.diagnostic("earlier_marker", false);
        mock.state.lock().unwrap().fail_info = true;
        adapter.on_run_ended(RunOutcome::Succeeded);
        adapter.diagnostic("newer_marker", false);
        let (labels, taken, finishes) = drain_marked(&mut adapter).await;
        assert_marked_order(&labels);
        assert_eq!(finishes, 1);
        assert!(
            taken.is_none(),
            "failed capture gives no evidence: {labels:?}"
        );
        mock.stop();

        // Отмена фазой прерывания: тот же порядок, доказательства нет.
        let (mock, mut adapter) = bench(true).await;
        let command = Uuid::from_u128(0x2590_0000_0000_0000_0000_0000_0000_00b2);
        assert!(matches!(
            transmit(&mut adapter, &tx(command, SECRET)).await,
            TransmitOutcome::Accepted(_)
        ));
        adapter.diagnostic("earlier_marker", false);
        mock.state.lock().unwrap().hang_message = true;
        adapter.on_run_ended(RunOutcome::Succeeded);
        adapter.diagnostic("newer_marker", false);
        assert!(matches!(
            adapter.interrupt().await,
            crate::adapter::InterruptOutcome::Acknowledged
        ));
        let (labels, taken, finishes) = drain_marked(&mut adapter).await;
        assert_marked_order(&labels);
        assert_eq!(finishes, 1);
        assert!(
            taken.is_none(),
            "cancelled capture gives no evidence: {labels:?}"
        );
        mock.stop();
    }
}
