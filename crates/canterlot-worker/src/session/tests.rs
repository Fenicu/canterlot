use super::*;

#[allow(dead_code)]
#[path = "../../tests/it/support/mod.rs"]
pub(super) mod support;

#[test]
fn test_runtime_dir_stays_inside_storage() {
    let root = tempfile::tempdir().unwrap();
    let runtime = default_runtime_dir(&root.path().join("store")).unwrap();
    assert!(runtime.starts_with(root.path()));
}

/// Преflight не открывает журнал умершего сопровождения на запись: оборванный хвост
/// остаётся, и объявление потерянного журнала по-прежнему видит снимок неполным.
/// Иначе ввод, чья передача могла начаться, вернулся бы в очередь.
#[test]
fn the_preflight_scan_leaves_a_torn_dead_journal_incomplete() {
    use canterlot_journal::{Journal, JournalId, JournalOptions};
    use canterlot_proto::worker::v1::{InputTransmissionStarted, RecordBody, record_body};
    use prost::Message;

    let dir = tempfile::tempdir().unwrap();
    let sj = dir.path().join("sj");
    let mut journal =
        Journal::create(&sj, JournalId(Uuid::now_v7()), JournalOptions::default()).unwrap();
    journal
        .append(
            &RecordBody {
                body: Some(record_body::Body::TransmissionStarted(
                    InputTransmissionStarted {
                        command_id: "sent".into(),
                        dispatch_attempt: 1,
                        machine_time_ms: 1,
                    },
                )),
            }
            .encode_to_vec(),
        )
        .unwrap();
    journal.append(b"next record").unwrap();
    drop(journal);
    let segment = sj.join(format!("seg-{:020}.log", 1));
    let bytes = std::fs::read(&segment).unwrap();
    std::fs::write(&segment, &bytes[..bytes.len() - 3]).unwrap();

    let dead = scan_dead_journal(&sj).unwrap().unwrap();
    let cut = dead.last_intact_seq;
    assert_eq!(cut, 1);
    assert!(dead.cut);
    assert!(Journal::open_read_only(&sj).unwrap().incomplete());

    // Сверка не восстанавливает хвост: снимок остаётся неполным и после неё.
    canterlot_journal::resolve_truncation_at(&sj, cut, TruncationDecision::Resume).unwrap();
    assert!(scan_dead_journal(&sj).unwrap().is_some());
    assert!(Journal::open_read_only(&sj).unwrap().incomplete());

    // Печать переживает рестарт: повторный скан её не трогает, снимок всё ещё неполон.
    canterlot_journal::resolve_truncation_at(&sj, cut, TruncationDecision::Seal).unwrap();
    assert!(scan_dead_journal(&sj).unwrap().is_none());
    assert!(Journal::open_read_only(&sj).unwrap().incomplete());
}

#[test]
fn hub_status_preserves_code_and_static_message() {
    for code in [
        tonic::Code::PermissionDenied,
        tonic::Code::InvalidArgument,
        tonic::Code::Unauthenticated,
    ] {
        let error = status_error(Status::new(code, "foreign_journal"));
        assert!(
            matches!(error, WorkerError::Hub { code: actual, message } if actual == code && message == "foreign_journal")
        );
    }
}

#[derive(Clone, Default)]
struct Logs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// Хаб держит стоп, пока его не обновят: повторы идут, но причина должна быть видна и не тонуть в них.
#[tokio::test(flavor = "current_thread")]
async fn hub_refusal_of_a_journal_record_is_logged_once_with_its_reason() {
    use tracing::instrument::WithSubscriber;
    let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
        status: Some((tonic::Code::InvalidArgument, "unknown_record")),
        ..Default::default()
    })
    .await;
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let worker = Worker::new(hub.config.clone(), store);
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown).with_subscriber(subscriber));
    for _ in 0..3 {
        timeout(Duration::from_secs(3), async {
            while !matches!(hub.event().await, support::Observed::Hello(..)) {}
        })
        .await
        .unwrap();
    }
    stop.send_replace(true);
    join.await.unwrap().unwrap();
    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert_eq!(
        logs.matches("kind=\"journal_refused\"").count(),
        1,
        "{logs}"
    );
    assert!(logs.contains("reason=unknown_record"), "{logs}");
}

#[tokio::test(flavor = "current_thread")]
async fn stalled_store_does_not_delay_inbound_or_heartbeat_timers() {
    let (mut hub, store) = support::ProtocolHub::start(support::Behavior::default()).await;
    let worker = Worker::new(hub.config.clone(), store);
    let mut state = worker.state();
    let async_thread = std::thread::current().id();
    let delay = worker.store.call(move |_| {
        assert_ne!(std::thread::current().id(), async_thread);
        std::thread::sleep(Duration::from_millis(350));
        Ok(())
    });
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    timeout(Duration::from_secs(3), async {
        while *state.borrow_and_update() != SessionState::Live {
            state.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let delay = tokio::spawn(delay);
    hub.send(ControlDown {
        msg: Some(control_down::Msg::Command(Command {
            command_id: Uuid::now_v7().to_string(),
            kind: Some(command::Kind::CancelInput(CancelInput::default())),
            ..Default::default()
        })),
    })
    .await;
    let mut last = 0;
    let started = Instant::now();
    timeout(Duration::from_secs(3), async {
        while started.elapsed() < Duration::from_millis(400) {
            assert!(!matches!(*state.borrow(), SessionState::Backoff { .. }));
            if let support::Observed::Control(message) = hub.event().await
                && let Some(control_up::Msg::Heartbeat(h)) = message.msg
            {
                assert!(h.seq > last, "heartbeat ACK processing stalled");
                last = h.seq;
            }
        }
    })
    .await
    .unwrap();
    assert!(last >= 5);
    delay.await.unwrap().unwrap();
    stop.send_replace(true);
    join.await.unwrap().unwrap();
}

#[allow(dead_code)]
#[path = "../../tests/it/support/frozen_clock.rs"]
mod frozen_clock;

struct WaitingWorker {
    hub: support::ProtocolHub,
    state: watch::Receiver<SessionState>,
    stop: watch::Sender<bool>,
    join: tokio::task::JoinHandle<Result<(), WorkerError>>,
    client: Option<crate::session_store::StoreClient>,
    logs: Logs,
}

impl WaitingWorker {
    async fn start(backoff: Duration, fail: bool) -> Self {
        use tracing::instrument::WithSubscriber;

        let (hub, mut store) = support::ProtocolHub::start(support::Behavior::default()).await;
        let mut hub = hub;
        initialize_generation(&mut store, hub.config.restore_generation).unwrap();
        if fail {
            store.fail_next_write_with_disk_full();
        }
        hub.config.timers.backoff_min = backoff;
        hub.config.timers.backoff_max = backoff;
        let worker = Worker::new(hub.config.clone(), store);
        let state = worker.state();
        let client = worker.store.client();
        let logs = Logs::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown).with_subscriber(subscriber));
        Self {
            hub,
            state,
            stop,
            join,
            client: Some(client),
            logs,
        }
    }

    async fn wait(&mut self, wanted: impl Fn(&SessionState) -> bool) {
        loop {
            {
                let state = self.state.borrow_and_update();
                if wanted(&state) {
                    return;
                }
            }
            self.state.changed().await.unwrap();
        }
    }

    async fn wait_live(&mut self) {
        self.wait(|state| *state == SessionState::Live).await;
    }

    async fn wait_storage_wait(&mut self) {
        self.wait(|state| matches!(state, SessionState::Backoff { .. }))
            .await;
    }

    fn log_text(&self) -> String {
        String::from_utf8(self.logs.0.lock().unwrap().clone()).unwrap()
    }

    fn data_dir(&self) -> std::path::PathBuf {
        self.hub.config.data_dir.clone()
    }

    async fn finish(mut self) -> Result<(), WorkerError> {
        self.client.take();
        self.stop.send_replace(true);
        self.join.await.unwrap()
    }

    async fn finish_restart(mut self) -> (Result<(), WorkerError>, String) {
        let logs = self.logs.clone();
        self.client.take();
        let result = self.join.await.unwrap();
        let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        (result, text)
    }
}

async fn send_cancel(hub: &support::ProtocolHub) {
    hub.send(ControlDown {
        msg: Some(control_down::Msg::Command(Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            execution_id: Uuid::now_v7().to_string(),
            execution_generation: 1,
            kind: Some(command::Kind::CancelInput(CancelInput::default())),
        })),
    })
    .await;
}

fn make_unwritable(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o500)).unwrap();
}

fn make_writable(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_enospc_store_write_waits_for_storage_without_reconnecting() {
    frozen_clock::run(async {
        let mut worker = WaitingWorker::start(Duration::from_millis(100), true).await;
        worker.wait_live().await;
        let data_dir = worker.data_dir();
        make_unwritable(&data_dir);
        send_cancel(&worker.hub).await;
        worker.wait_storage_wait().await;
        assert_eq!(
            worker.log_text().matches("kind=\"disk_full\"").count(),
            1,
            "{}",
            worker.log_text()
        );
        tokio::time::advance(Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert!(matches!(
            *worker.state.borrow(),
            SessionState::Backoff { .. }
        ));
        assert!(!worker.join.is_finished());
        make_writable(&data_dir);
        worker.finish().await.unwrap();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn storage_wait_keeps_waiting_while_probes_keep_failing() {
    frozen_clock::run(async {
        let mut worker = WaitingWorker::start(Duration::from_millis(100), true).await;
        worker.wait_live().await;
        let data_dir = worker.data_dir();
        make_unwritable(&data_dir);
        send_cancel(&worker.hub).await;
        worker.wait_storage_wait().await;
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(1)).await;
            tokio::task::yield_now().await;
            assert!(matches!(
                *worker.state.borrow(),
                SessionState::Backoff { .. }
            ));
            assert!(!worker.join.is_finished());
        }
        make_writable(&data_dir);
        worker.finish().await.unwrap();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn storage_recovery_returns_the_restart_exit() {
    frozen_clock::run(async {
        let mut worker = WaitingWorker::start(Duration::from_millis(100), true).await;
        worker.wait_live().await;
        send_cancel(&worker.hub).await;
        worker.wait_storage_wait().await;
        assert_eq!(
            worker.log_text().matches("kind=\"disk_full\"").count(),
            1,
            "{}",
            worker.log_text()
        );
        tokio::time::advance(Duration::from_millis(100)).await;
        let (result, logs) = worker.finish_restart().await;
        let error = result.unwrap_err();
        assert!(matches!(error, WorkerError::StorageRestart));
        assert_eq!(error.exit_code(), Some(STORAGE_RESTART_EXIT_CODE));
        assert_eq!(logs.matches("kind=\"disk_recovered\"").count(), 1, "{logs}");
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_during_the_storage_wait_exits_normally() {
    frozen_clock::run(async {
        let mut worker = WaitingWorker::start(Duration::from_millis(100), true).await;
        worker.wait_live().await;
        let data_dir = worker.data_dir();
        make_unwritable(&data_dir);
        send_cancel(&worker.hub).await;
        worker.wait_storage_wait().await;
        make_writable(&data_dir);
        worker.finish().await.unwrap();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_command_against_a_closed_store_slot_enters_storage_wait_without_panicking() {
    frozen_clock::run(async {
        let mut worker = WaitingWorker::start(Duration::from_millis(100), false).await;
        worker.wait_live().await;
        worker
            .client
            .as_ref()
            .unwrap()
            .call(|slot| {
                slot.take();
                Ok(())
            })
            .await
            .unwrap();
        send_cancel(&worker.hub).await;
        worker.wait_storage_wait().await;
        assert!(matches!(
            *worker.state.borrow(),
            SessionState::Backoff { .. }
        ));
        worker.finish().await.unwrap();
    })
    .await;
}

/// Предохранитель ожидания состояния, а не срок поведения. Старт и переподключение пишут журнал
/// с fsync, а на общем диске /tmp под сборками один fsync идёт до 6,5 с.
const STATE_WAIT: Duration = Duration::from_secs(30);

async fn wait_live(state: &mut watch::Receiver<SessionState>) {
    timeout(STATE_WAIT, async {
        while *state.borrow_and_update() != SessionState::Live {
            state.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
}

async fn wait_backoff(state: &mut watch::Receiver<SessionState>) {
    timeout(STATE_WAIT, async {
        while !matches!(*state.borrow_and_update(), SessionState::Backoff { .. }) {
            state.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
}

fn cancel_command() -> (Command, String, String) {
    let target = Uuid::now_v7().to_string();
    let command = Command {
        command_id: Uuid::now_v7().to_string(),
        dispatch_attempt: 1,
        execution_id: Uuid::now_v7().to_string(),
        execution_generation: 1,
        kind: Some(command::Kind::CancelInput(CancelInput {
            target_command_id: target.clone(),
            target_dispatch_attempt: 1,
        })),
    };
    let command_id = command.command_id.clone();
    (command, command_id, target)
}

fn seed_stored_cancels(store: &mut WorkerStore, count: usize) -> Vec<String> {
    let mut targets = Vec::with_capacity(count);
    for _ in 0..count {
        let (command, _, target) = cancel_command();
        assert!(matches!(
            store.accept_command(&command).unwrap(),
            Accept::Stored { .. }
        ));
        targets.push(target);
    }
    targets
}

async fn collect_cancel_wons(
    hub: &mut support::ProtocolHub,
    count: usize,
    gate: &tokio::sync::Notify,
) -> Vec<String> {
    let mut seen = Vec::with_capacity(count);
    // Каждый итог проходит запись в журнал с fsync: 40 итогов на занятом диске шли дольше 15 с
    // (24 и 36 из 40). Срок только против зависания.
    let result = timeout(Duration::from_secs(60), async {
        while seen.len() < count {
            // Тестовый шлагбаум открывает по одной передаче, как и боевой слот.
            gate.notify_one();
            if let support::Observed::Control(message) = hub.event().await
                && let Some(control_up::Msg::CjRecords(batch)) = message.msg
            {
                for record in batch.records {
                    if let Some(record_body::Body::CancelWon(fact)) =
                        record.body.and_then(|body| body.body)
                    {
                        seen.push(fact.command_id);
                    }
                }
            }
        }
    })
    .await;
    if result.is_err() {
        panic!(
            "only {} of {count} cancel outcomes arrived: {seen:?}",
            seen.len()
        );
    }
    seen
}

async fn wait_command_stored(hub: &mut support::ProtocolHub, command_id: &str) {
    timeout(Duration::from_secs(8), async {
        loop {
            if let support::Observed::Control(message) = hub.event().await
                && let Some(control_up::Msg::CjRecords(batch)) = message.msg
                && batch.records.iter().any(|record| {
                    matches!(
                        record.body.as_ref().and_then(|body| body.body.as_ref()),
                        Some(record_body::Body::CommandStored(fact))
                            if fact.command_id == command_id
                    )
                })
            {
                return;
            }
        }
    })
    .await
    .unwrap();
}

async fn wait_cancel_won(hub: &mut support::ProtocolHub, target: &str) {
    timeout(Duration::from_secs(8), async {
        loop {
            if let support::Observed::Control(message) = hub.event().await
                && let Some(control_up::Msg::CjRecords(batch)) = message.msg
                && batch.records.iter().any(|record| {
                    matches!(
                        record.body.as_ref().and_then(|body| body.body.as_ref()),
                        Some(record_body::Body::CancelWon(fact))
                            if fact.command_id == target
                    )
                })
            {
                return;
            }
        }
    })
    .await
    .unwrap();
}

// Ждёт следующий пакет CJ с итогом CancelWon по цели и возвращает число таких записей в нём.
async fn next_cancel_won(hub: &mut support::ProtocolHub, target: &str) -> usize {
    loop {
        if let support::Observed::Control(message) = hub.event().await
            && let Some(control_up::Msg::CjRecords(batch)) = message.msg
        {
            let won = batch
                .records
                .iter()
                .filter(|record| {
                    matches!(
                        record.body.as_ref().and_then(|body| body.body.as_ref()),
                        Some(record_body::Body::CancelWon(fact))
                            if fact.command_id == target
                    )
                })
                .count();
            if won > 0 {
                return won;
            }
        }
    }
}

// Команда принята в хранилище и подтверждена хабу, но сеанс оборвался до передачи
// её исполнению: после переподключения команда должна дойти до исполнения.
#[tokio::test]
async fn stored_but_unhanded_command_is_routed_after_reconnect() {
    let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
        capabilities: vec!["exec_v1".to_owned()],
        ..Default::default()
    })
    .await;
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut worker = Worker::new(hub.config.clone(), store);
    worker.command_gate = Some(gate.clone());
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    let (command, command_id, target) = cancel_command();
    hub.send(ControlDown {
        msg: Some(control_down::Msg::Command(command)),
    })
    .await;
    wait_command_stored(&mut hub, &command_id).await;
    hub.fail(Status::unavailable("drop")).await;
    wait_backoff(&mut state).await;
    wait_live(&mut state).await;
    gate.notify_one();
    wait_cancel_won(&mut hub, &target).await;
    stop.send_replace(true);
    join.await.unwrap().unwrap();
}

// Повторная отдача принятой команды идёт через обычный слот исполнения:
// пока передача ждёт, пульс и приём журнала не останавливаются.
#[tokio::test]
async fn replay_does_not_block_the_session_loop_while_handoff_pends() {
    let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
        capabilities: vec!["exec_v1".to_owned()],
        ..Default::default()
    })
    .await;
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut worker = Worker::new(hub.config.clone(), store);
    worker.command_gate = Some(gate.clone());
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    let (command, command_id, _) = cancel_command();
    hub.send(ControlDown {
        msg: Some(control_down::Msg::Command(command)),
    })
    .await;
    wait_command_stored(&mut hub, &command_id).await;
    let mut heartbeats = 0;
    timeout(Duration::from_secs(5), async {
        while heartbeats < 5 {
            if let support::Observed::Control(message) = hub.event().await
                && let Some(control_up::Msg::Heartbeat(_)) = message.msg
            {
                heartbeats += 1;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(*state.borrow(), SessionState::Live);
    gate.notify_one();
    stop.send_replace(true);
    join.await.unwrap().unwrap();
}

// Накопленная очередь доигрывания не должна закрывать приём входящего потока:
// иначе пульс перестаёт подтверждаться и попытка рвётся на том же backlog.
#[tokio::test]
async fn a_replay_backlog_does_not_stop_heartbeats() {
    let (mut hub, mut store) = support::ProtocolHub::start(support::Behavior {
        capabilities: vec!["exec_v1".to_owned()],
        ..Default::default()
    })
    .await;
    let _targets = seed_stored_cancels(&mut store, 40);
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut worker = Worker::new(hub.config.clone(), store);
    worker.command_gate = Some(gate.clone());
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    let mut heartbeats = 0;
    timeout(Duration::from_secs(5), async {
        while heartbeats < 5 {
            tokio::select! {
                event = hub.event() => {
                    if let support::Observed::Control(message) = event
                        && let Some(control_up::Msg::Heartbeat(_)) = message.msg
                    {
                        heartbeats += 1;
                    }
                }
                changed = state.changed() => {
                    changed.unwrap();
                    assert_eq!(
                        *state.borrow_and_update(),
                        SessionState::Live,
                        "the replay backlog must not reconnect the session"
                    );
                }
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(*state.borrow(), SessionState::Live);
    stop.send_replace(true);
    join.await.unwrap().unwrap();
}

// После переподключения большой backlog доигрывается по одной команде
// в порядке inbox, и каждая команда доходит до исполнения ровно один раз.
#[tokio::test]
async fn a_replay_backlog_is_handed_over_in_inbox_order() {
    let (mut hub, mut store) = support::ProtocolHub::start(support::Behavior {
        capabilities: vec!["exec_v1".to_owned()],
        ..Default::default()
    })
    .await;
    let targets = seed_stored_cancels(&mut store, 40);
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let mut worker = Worker::new(hub.config.clone(), store);
    worker.command_gate = Some(gate.clone());
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    hub.fail(Status::unavailable("drop")).await;
    wait_backoff(&mut state).await;
    wait_live(&mut state).await;
    let delivered = collect_cancel_wons(&mut hub, targets.len(), &gate).await;
    assert_eq!(delivered, targets, "inbox order, each command once");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut extra = 0;
    while let Ok(support::Observed::Control(message)) = hub.events.try_recv() {
        if let Some(control_up::Msg::CjRecords(batch)) = message.msg {
            extra += batch
                .records
                .iter()
                .filter(|record| {
                    matches!(
                        record.body.as_ref().and_then(|body| body.body.as_ref()),
                        Some(record_body::Body::CancelWon(_))
                    )
                })
                .count();
        }
    }
    assert_eq!(extra, 0, "no command outcome may be repeated");
    stop.send_replace(true);
    join.await.unwrap().unwrap();
}

// Команда, уже отданная исполнению, после переподключения не исполняется
// дважды: повторная отдача пропущенных команд не должна дублировать итог.
// Одна запись CJ больше пакета не должна запирать управляющий поток:
// хаб получает на её месте безвредную отметку, как и в потоке данных.
#[test]
fn an_oversized_cj_record_is_replaced_instead_of_blocking_the_session() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut store = WorkerStore::open(root.path()).unwrap();
    let journal = store.cj_journal_id().unwrap();
    let first = store
        .append_cj_fact(record_body::Body::AdapterDiagnostic(AdapterDiagnostic {
            execution_id: Uuid::nil().to_string(),
            kind: "test".into(),
            event_type: "x".repeat(600 * 1024),
            ..Default::default()
        }))
        .unwrap();
    let second = store
        .append_cj_fact(record_body::Body::CommandStored(CommandStored::default()))
        .unwrap();
    let (message, last) = batch_for_session(&store, first, true, false, false)
        .unwrap()
        .expect("a batch is sent");
    let Some(control_up::Msg::CjRecords(batch)) = message.msg else {
        panic!("expected CjRecords");
    };
    assert_eq!(batch.journal_id, journal.to_string());
    assert_eq!(batch.records.len(), 1);
    assert_eq!(batch.records[0].seq, first);
    assert!(matches!(
        batch.records[0].body.as_ref().and_then(|body| body.body.as_ref()),
        Some(record_body::Body::AdapterDiagnostic(diagnostic))
            if diagnostic.event_type == "record_too_large"
    ));
    assert_eq!(last, first);
    // Следующая запись не заперта заменённой: она уходит следующим пакетом.
    let (message, last) = batch_for_session(&store, first + 1, true, false, false)
        .unwrap()
        .expect("the next batch is sent");
    let Some(control_up::Msg::CjRecords(batch)) = message.msg else {
        panic!("expected CjRecords");
    };
    assert_eq!(batch.records.len(), 1);
    assert_eq!(batch.records[0].seq, second);
    assert_eq!(last, second);
}

// Факты задач на месте не уходят на соединение без `jobs_inplace_v1`: хаб без неё отказал бы
// всей партии, а факты ушли бы потерянными. Запись держит журнал, остальные ждут за ней.
#[test]
fn job_facts_stay_in_the_journal_until_a_negotiated_connection() {
    use canterlot_proto::worker::v1::{JobDispatched, JobFinished};
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut store = WorkerStore::open(root.path()).unwrap();
    let before = store
        .append_cj_fact(record_body::Body::CommandStored(CommandStored::default()))
        .unwrap();
    let dispatched = store
        .append_cj_fact(record_body::Body::JobDispatched(JobDispatched {
            job_id: Uuid::now_v7().to_string(),
            attempt: 1,
            ..Default::default()
        }))
        .unwrap();
    let after = store
        .append_cj_fact(record_body::Body::CommandStored(CommandStored::default()))
        .unwrap();
    store
        .append_cj_fact(record_body::Body::JobFinished(JobFinished::default()))
        .unwrap();

    let seqs = |negotiated: bool| -> Vec<u64> {
        let Some((message, _)) = batch_for_session(&store, before, true, negotiated, true).unwrap()
        else {
            return vec![];
        };
        let Some(control_up::Msg::CjRecords(batch)) = message.msg else {
            panic!("expected CjRecords");
        };
        batch.records.iter().map(|record| record.seq).collect()
    };
    assert_eq!(
        seqs(false),
        [before],
        "the batch stops at the first job fact"
    );
    assert_eq!(seqs(true), [before, dispatched, after, after + 1]);
    // Журнал ничего не потерял: после согласования записи уходят по порядку.
    assert!(crate::store::requires_jobs(&RecordBody {
        body: Some(record_body::Body::JobStarted(Default::default()))
    }));
}

#[test]
fn carrier_facts_stay_in_the_journal_until_runners_are_negotiated() {
    use canterlot_proto::worker::v1::{SourceCleaned, SourceStageFailed, SourceStaged};
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut store = WorkerStore::open(root.path()).unwrap();
    let before = store
        .append_cj_fact(record_body::Body::CommandStored(CommandStored::default()))
        .unwrap();
    let staged = store
        .append_cj_fact(record_body::Body::SourceStaged(SourceStaged::default()))
        .unwrap();
    store
        .append_cj_fact(record_body::Body::SourceStageFailed(
            SourceStageFailed::default(),
        ))
        .unwrap();
    store
        .append_cj_fact(record_body::Body::SourceCleaned(SourceCleaned::default()))
        .unwrap();
    let seqs = |negotiated: bool| -> Vec<u64> {
        let Some((message, _)) = batch_for_session(&store, before, true, true, negotiated).unwrap()
        else {
            return vec![];
        };
        let Some(control_up::Msg::CjRecords(batch)) = message.msg else {
            panic!("expected CjRecords");
        };
        batch.records.iter().map(|record| record.seq).collect()
    };
    assert_eq!(
        seqs(false),
        [before],
        "the batch stops at the first carrier fact"
    );
    assert_eq!(seqs(true), [before, staged, staged + 1, staged + 2]);
}

// Факты задач на месте и несущей пишутся в журнал управления мимо цикла сеанса. Они уходят
// хабу сразу, а не со следующим heartbeat: иначе `job run --wait` ждал бы лишний период.
#[tokio::test]
async fn a_cj_fact_appended_outside_the_session_loop_ships_without_waiting_for_a_heartbeat() {
    let (mut hub, store) = support::ProtocolHub::start(support::Behavior::default()).await;
    hub.config.timers.heartbeat = Duration::from_secs(3600);
    let worker = Worker::new(hub.config.clone(), store);
    let client = worker.store.client();
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    let seq = client
        .call(|slot| {
            Ok(store_mut(slot)?
                .append_cj_fact(record_body::Body::CommandStored(CommandStored::default()))?)
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(10), async {
        loop {
            if let support::Observed::Control(message) = hub.event().await
                && let Some(control_up::Msg::CjRecords(batch)) = message.msg
                && batch.records.iter().any(|record| record.seq == seq)
            {
                break;
            }
        }
    })
    .await
    .expect("the fact reaches the hub before the next heartbeat");
    drop(client);
    stop.send_replace(true);
    join.await.unwrap().unwrap();
}

// Подтверждение за пределами отправленного — ошибка протокола хаба,
// а не повод отравить журнал и уйти в ожидание диска.
#[tokio::test]
async fn cj_ack_beyond_the_sent_sequence_keeps_the_store_healthy() {
    let (hub, mut store) = support::ProtocolHub::start(support::Behavior {
        ack_override: Some(100),
        ..Default::default()
    })
    .await;
    seed_stored_cancels(&mut store, 1);
    let worker = Worker::new(hub.config.clone(), store);
    let client = worker.store.client();
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_backoff(&mut state).await;
    client
        .call(|slot| {
            store_mut(slot)?;
            Ok(())
        })
        .await
        .expect("a foreign ack must not poison the store");
    assert!(!join.is_finished(), "the worker keeps retrying");
    drop(client);
    stop.send_replace(true);
    join.await.unwrap().unwrap();
}

// Зависший сбор метрик не должен держать переподключение и остановку:
// результат не нужен сеансу, который уже рвётся.
struct HangingMetrics {
    started: std::sync::Arc<tokio::sync::Notify>,
    calls: std::sync::atomic::AtomicU32,
}

impl HangingMetrics {
    fn new() -> Self {
        Self {
            started: std::sync::Arc::new(tokio::sync::Notify::new()),
            calls: std::sync::atomic::AtomicU32::new(0),
        }
    }

    fn calls(&self) -> u32 {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl crate::machine::metrics::MetricsSource for HangingMetrics {
    async fn sample(
        &self,
        _executions: Vec<crate::machine::metrics::ExecutionProbe>,
    ) -> Result<MachineMetrics, crate::machine::metrics::MetricsError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.started.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_hung_metrics_sample_does_not_block_reconnect() {
    let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
        capabilities: vec!["pilot_v1".to_owned()],
        ..Default::default()
    })
    .await;
    hub.config.machine.metrics_interval = Duration::from_millis(20);
    let metrics = std::sync::Arc::new(HangingMetrics::new());
    let worker = Worker::new(hub.config.clone(), store).with_metrics_source(metrics.clone());
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    timeout(Duration::from_secs(2), metrics.started.notified())
        .await
        .expect("the metrics sample started");
    hub.fail(Status::unavailable("drop")).await;
    wait_backoff(&mut state).await;
    stop.send_replace(true);
    join.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_hung_metrics_sample_is_not_started_again_after_reconnects() {
    let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
        capabilities: vec!["pilot_v1".to_owned()],
        ..Default::default()
    })
    .await;
    hub.config.machine.metrics_interval = Duration::from_millis(20);
    let metrics = std::sync::Arc::new(HangingMetrics::new());
    let worker = Worker::new(hub.config.clone(), store).with_metrics_source(metrics.clone());
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    timeout(Duration::from_secs(2), metrics.started.notified())
        .await
        .expect("the metrics sample started");
    for _ in 0..3 {
        hub.fail(Status::unavailable("drop")).await;
        wait_backoff(&mut state).await;
        wait_live(&mut state).await;
        // Даём новому подключению дойти до срока метрик: без общей задачи оно
        // запустило бы ещё один зависший сбор.
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert_eq!(
        metrics.calls(),
        1,
        "a hung sample must not be started again across reconnects"
    );
    stop.send_replace(true);
    join.await.unwrap().unwrap();
}

#[tokio::test]
async fn handled_command_is_not_routed_twice_after_reconnect() {
    // На первом подключении хаб подтверждает только квитанцию команды (seq 1), итог (seq 2) остаётся без подтверждения.
    // С подтверждением всего подряд итог мог попасть в «принятое хабом» до обрыва (под нагрузкой
    // задача подтверждения успевала раньше обрыва), и повторять было нечего. Срок ожидания
    // подтверждения длинный, чтобы пакет не ушёл повторно по таймеру внутри первого подключения.
    let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
        capabilities: vec!["exec_v1".to_owned()],
        ack_cap_first_connection: Some(1),
        ..Default::default()
    })
    .await;
    hub.config.timers.range_ack = Duration::from_secs(30);
    let worker = Worker::new(hub.config.clone(), store);
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let join = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    let (command, _, target) = cancel_command();
    hub.send(ControlDown {
        msg: Some(control_down::Msg::Command(command)),
    })
    .await;
    wait_cancel_won(&mut hub, &target).await;
    hub.fail(Status::unavailable("drop")).await;
    wait_backoff(&mut state).await;
    wait_live(&mut state).await;
    // Неподтверждённый итог переотправляется после переподключения: ждём его по событию,
    // а не фиксированной паузой (под нагрузкой 2 с не хватало).
    let won = timeout(Duration::from_secs(8), next_cancel_won(&mut hub, &target))
        .await
        .expect("command outcome must be redelivered after reconnect");
    assert_eq!(won, 1, "command outcome must be delivered exactly once");
    let again = timeout(Duration::from_secs(2), next_cancel_won(&mut hub, &target)).await;
    assert!(
        again.is_err(),
        "command outcome must be delivered exactly once"
    );
    stop.send_replace(true);
    join.await.unwrap().unwrap();
}

/// Клиент воркера строит TLS через провайдер процесса, а провайдер aws-lc-rs
/// предлагает X25519MLKEM768 первым: иначе воркер отправил бы классический ключ
/// и хаб согласовал бы X25519, хотя обе стороны умеют постквантовую группу.
#[test]
fn hub_client_provider_offers_post_quantum_hybrid_first() {
    crate::tls::install_crypto_provider();
    let installed =
        rustls::crypto::CryptoProvider::get_default().expect("process-wide Rustls provider");
    assert_eq!(
        installed.kx_groups.first().map(|group| group.name()),
        Some(rustls::NamedGroup::X25519MLKEM768)
    );
}

/// Запечатанный `SJ` после рестарта не считается расхождением: набор печатей живёт в
/// файле `sealed`, и объявление потерянного журнала возвращает его до рукопожатия.
/// Иначе больший курсор хаба уронил бы воркер фатальным `StateDivergence`.
#[test]
fn a_sealed_sj_is_not_a_state_divergence_after_a_restart() {
    let sealed_id = Uuid::now_v7();
    let hello = Hello {
        cj_journal_id: Uuid::now_v7().to_string(),
        cursors: vec![JournalCursor {
            journal_id: sealed_id.to_string(),
            first_stored_seq: 1,
            last_seq: 2,
            acked_seq_known_to_worker: 2,
        }],
        ..Default::default()
    };
    let accepted = Accepted {
        committed: vec![JournalCommitted {
            journal_id: sealed_id.to_string(),
            committed_seq: 5,
        }],
        ..Default::default()
    };
    assert!(matches!(
        super::data::committed(&hello, &accepted, &HashSet::new()),
        Err(WorkerError::StateDivergence)
    ));
    let sealed = HashSet::from([sealed_id]);
    let committed = super::data::committed(&hello, &accepted, &sealed).unwrap();
    assert_eq!(committed.get(&sealed_id), Some(&2));
}

#[test]
fn instruction_queue_does_not_displace_a_waiting_request() {
    let mut queue = std::collections::VecDeque::new();
    assert!(super::push_bounded(&mut queue, 1, 2));
    assert!(super::push_bounded(&mut queue, 2, 2));
    assert!(!super::push_bounded(&mut queue, 3, 2));
    assert_eq!(queue.into_iter().collect::<Vec<_>>(), vec![1, 2]);
}

#[test]
fn versioned_reader_floor_preserves_generation_mismatch_and_rewrites() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let first = Uuid::now_v7();
    let other = Uuid::now_v7();
    let mut store = WorkerStore::open(root.path()).unwrap();
    store.set_restore_generation(first).unwrap();
    store.ensure_bound_reader_floor().unwrap();
    let before = std::fs::read(root.path().join("hub.toml")).unwrap();
    assert!(matches!(
        initialize_generation(&mut store, other),
        Err(WorkerError::GenerationMismatch)
    ));
    assert_eq!(std::fs::read(root.path().join("hub.toml")).unwrap(), before);
    drop(store);
    let mut store = WorkerStore::open(root.path()).unwrap();
    initialize_generation(&mut store, first).unwrap();
    assert_eq!(std::fs::read(root.path().join("hub.toml")).unwrap(), before);
    assert_eq!(store.restore_generation().unwrap(), Some(first));
}

mod go_poll_lane_tests {
    use super::support;
    use crate::config::{OpenCodeConfig, WorkerConfig};
    use crate::go_profiles::GoProfiles;
    use crate::machine::go_poll::{
        GoPollOutcome, GoPollReply, GoPollRequest, GoUsagePoller, PollFailure,
    };
    use crate::machine::go_usage::{GoUsage, UsageError, WindowStatus, WindowUsage};
    use crate::session::go_poll::{NamedGoPollPollerFactory, NamedGoPollStart};
    use crate::session::{SessionState, Worker, WorkerError};
    use canterlot_proto::limits::{valid_go_usage_poll, valid_go_usage_poll_result};
    use canterlot_proto::worker::v1::{
        ControlDown, ControlUp, GoUsagePoll, GoUsagePollFailureCode, GoUsagePollResult, Hello,
        LimitObservation, LimitWindow, PollLimits, StreamKind, control_down, control_up,
    };
    use chrono::{DateTime, Utc};
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use tokio::sync::{mpsc, oneshot, watch};
    use tonic::Status;
    use uuid::Uuid;

    const ACCOUNT: &str = "go-primary";
    const PROFILE_ID: &str = "00000000-0000-4a00-8000-000000000005";
    const BINDING_REVISION: &str = "00000000-0000-4000-8000-000000000006";
    const ATTEMPT: u64 = 7;
    const RESERVATIONS: usize = 4;

    fn utc(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .expect("fixed UTC timestamp")
            .with_timezone(&Utc)
    }

    fn simple_usage() -> GoUsage {
        let window = |percent: u8, resets_at: &str| WindowUsage {
            status: WindowStatus::Ok,
            percent,
            resets_at: utc(resets_at),
        };
        GoUsage {
            rolling: window(0, "2026-12-17T17:00:00Z"),
            weekly: window(30, "2026-12-21T00:00:00Z"),
            monthly: window(50, "2027-01-01T00:00:00Z"),
        }
    }

    struct GatedCall {
        request: GoPollRequest,
        release: oneshot::Sender<GoPollReply>,
    }

    struct ArmedDrop {
        counter: Arc<AtomicUsize>,
        armed: bool,
    }

    impl Drop for ArmedDrop {
        fn drop(&mut self) {
            if self.armed {
                self.counter.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    fn gated_start(
        calls: mpsc::UnboundedSender<GatedCall>,
        started: Arc<AtomicUsize>,
        cancelled: Arc<AtomicUsize>,
    ) -> NamedGoPollStart {
        Arc::new(move |request| {
            started.fetch_add(1, Ordering::SeqCst);
            let fallback = request.clone();
            let calls = calls.clone();
            let cancelled = Arc::clone(&cancelled);
            Box::pin(async move {
                let mut guard = ArmedDrop {
                    counter: cancelled,
                    armed: true,
                };
                let (release, wait) = oneshot::channel();
                if calls.send(GatedCall { request, release }).is_err() {
                    guard.armed = false;
                    return GoPollReply {
                        correlation: fallback.clone(),
                        outcome: GoPollOutcome::Failure(PollFailure::Unavailable),
                    };
                }
                let reply = wait.await.unwrap_or(GoPollReply {
                    correlation: fallback,
                    outcome: GoPollOutcome::Failure(PollFailure::Unavailable),
                });
                guard.armed = false;
                reply
            })
        })
    }

    fn worker_request_for(request: &GoUsagePoll) -> GoPollRequest {
        GoPollRequest {
            account: request.account.clone(),
            profile_id: request.profile_id.clone(),
            binding_revision: request.binding_revision.clone(),
            attempt: request.attempt,
            restore_generation: Uuid::parse_str(&request.restore_generation)
                .expect("canonical restore UUID"),
            connection_id: Uuid::parse_str(&request.connection_id)
                .expect("canonical connection UUID"),
        }
    }

    fn assert_result_correlation(result: &GoUsagePollResult, request: &GoUsagePoll) {
        assert!(
            result.account == request.account
                && result.profile_id == request.profile_id
                && result.binding_revision == request.binding_revision
                && result.attempt == request.attempt
                && result.restore_generation == request.restore_generation
                && result.connection_id == request.connection_id,
            "named result must retain exact request correlation"
        );
    }

    fn request_for_hello(account: &str, attempt: u64, hello: &Hello) -> GoUsagePoll {
        GoUsagePoll {
            account: account.into(),
            profile_id: PROFILE_ID.into(),
            binding_revision: BINDING_REVISION.into(),
            attempt,
            restore_generation: hello.restore_generation.clone(),
            connection_id: hello.connection_id.clone(),
        }
    }

    fn send_success(call: GatedCall, fetched_at: DateTime<Utc>, usage: GoUsage) {
        let reply = GoPollReply {
            correlation: call.request,
            outcome: GoPollOutcome::Success { fetched_at, usage },
        };
        assert!(call.release.send(reply).is_ok(), "release successful poll");
    }

    struct FixedLimitsSource;

    fn with_legacy_opencode_owner(mut config: WorkerConfig) -> WorkerConfig {
        config.opencode = Some(OpenCodeConfig {
            executable: config.data_dir.join("fixture-opencode"),
            owner_config: Some(config.data_dir.join("fixture-opencode-config")),
            account: canterlot_proto::limits::OWNER_ACCOUNT.into(),
            ..Default::default()
        });
        config
    }

    #[async_trait::async_trait]
    impl crate::machine::limits::LimitsSource for FixedLimitsSource {
        async fn poll(&self, provider: &str) -> Vec<LimitObservation> {
            vec![LimitObservation {
                provider: provider.into(),
                window: LimitWindow::FiveHour as i32,
                used_permille: 420,
                resets_at_ms: 1_797_450_000_000,
                observed_machine_ms: 1,
                ..Default::default()
            }]
        }
    }

    struct RunningWorker {
        hub: support::ProtocolHub,
        state: watch::Receiver<SessionState>,
        stop: watch::Sender<bool>,
        join: tokio::task::JoinHandle<Result<(), WorkerError>>,
    }

    async fn spawn_live_worker(hub: support::ProtocolHub, worker: Worker) -> RunningWorker {
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        tokio::time::timeout(Duration::from_secs(10), async {
            while *state.borrow_and_update() != SessionState::Live {
                state.changed().await.expect("session state channel");
            }
        })
        .await
        .expect("worker must become live");
        RunningWorker {
            hub,
            state,
            stop,
            join,
        }
    }

    async fn start_worker_with_lane(
        start: NamedGoPollStart,
        configure: fn(WorkerConfig) -> WorkerConfig,
    ) -> RunningWorker {
        let (hub, store) = support::ProtocolHub::start(support::Behavior {
            capabilities: vec!["pilot_v1".into(), "go_usage_poll_v1".into()],
            ..Default::default()
        })
        .await;
        let mut worker = Worker::new(configure(hub.config.clone()), store)
            .with_limits_source(Arc::new(FixedLimitsSource));
        worker.go_poll_test_start = Some(start);
        let worker = worker
            .with_release_gates(canterlot_proto::release::ReleaseGates::tests_with_go_usage_poll());
        spawn_live_worker(hub, worker).await
    }

    async fn wait_live_again(worker: &mut RunningWorker) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while *worker.state.borrow_and_update() != SessionState::Live {
                worker.state.changed().await.expect("session state channel");
            }
        })
        .await
        .expect("worker must become live again");
    }

    async fn next_control_hello(hub: &mut support::ProtocolHub) -> Hello {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let support::Observed::Hello(hello, _) = hub.event().await
                    && hello.stream_kind == StreamKind::Control as i32
                {
                    return hello;
                }
            }
        })
        .await
        .expect("control hello event")
    }

    async fn next_control_up<F>(hub: &mut support::ProtocolHub, mut wanted: F) -> ControlUp
    where
        F: FnMut(&ControlUp) -> bool,
    {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let support::Observed::Control(message) = hub.event().await
                    && wanted(&message)
                {
                    return message;
                }
            }
        })
        .await
        .expect("expected control message")
    }

    async fn stop_worker(worker: RunningWorker) {
        worker.stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), worker.join)
            .await
            .expect("worker stop must finish")
            .expect("worker task")
            .expect("worker run result");
    }

    async fn start_gated_worker() -> (
        RunningWorker,
        mpsc::UnboundedReceiver<GatedCall>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        start_gated_worker_with_config(std::convert::identity).await
    }

    async fn start_gated_worker_with_config(
        configure: fn(WorkerConfig) -> WorkerConfig,
    ) -> (
        RunningWorker,
        mpsc::UnboundedReceiver<GatedCall>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        let (calls_tx, calls_rx) = mpsc::unbounded_channel();
        let started = Arc::new(AtomicUsize::new(0));
        let cancelled = Arc::new(AtomicUsize::new(0));
        let start = gated_start(calls_tx, Arc::clone(&started), Arc::clone(&cancelled));
        let worker = start_worker_with_lane(start, configure).await;
        (worker, calls_rx, started, cancelled)
    }

    #[tokio::test]
    async fn go_poll_lane_worker_sends_ordinary_limits_and_named_results_simultaneously() {
        let (mut worker, mut calls, _started, _cancelled) =
            start_gated_worker_with_config(with_legacy_opencode_owner).await;
        let hello = next_control_hello(&mut worker.hub).await;
        let request = request_for_hello(ACCOUNT, ATTEMPT, &hello);
        assert!(
            valid_go_usage_poll(&request),
            "request fixture must be valid"
        );
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(request.clone())),
            })
            .await;
        let call = tokio::time::timeout(Duration::from_secs(5), calls.recv())
            .await
            .expect("named poll reaches lane exchange")
            .expect("exchange channel");
        assert!(
            call.request == worker_request_for(&request),
            "worker lane must pin exact request"
        );
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::PollLimits(PollLimits {
                    provider: "opencode".into(),
                    owner_refresh: false,
                    account: String::new(),
                })),
            })
            .await;
        let report = next_control_up(&mut worker.hub, |message| {
            matches!(message.msg, Some(control_up::Msg::LimitsReport(_)))
        })
        .await;
        let Some(control_up::Msg::LimitsReport(report)) = report.msg else {
            panic!("legacy LimitsReport required");
        };
        assert!(
            report.observations.len() == 1 && report.observations[0].used_permille == 420,
            "ordinary LimitsReport must arrive while named poll is blocked"
        );
        send_success(call, utc("2026-12-17T12:00:00Z"), simple_usage());
        let reply = next_control_up(&mut worker.hub, |message| {
            matches!(message.msg, Some(control_up::Msg::GoUsagePollResult(_)))
        })
        .await;
        let Some(control_up::Msg::GoUsagePollResult(result)) = reply.msg else {
            panic!("named GoUsagePollResult required");
        };
        assert!(
            valid_go_usage_poll_result(&result),
            "named result over control stream must validate"
        );
        assert!(
            result.account == request.account
                && result.profile_id == request.profile_id
                && result.binding_revision == request.binding_revision
                && result.attempt == request.attempt
                && result.restore_generation == request.restore_generation
                && result.connection_id == request.connection_id,
            "named result must retain exact correlation"
        );
        stop_worker(worker).await;
    }

    #[tokio::test]
    async fn go_poll_lane_worker_named_backpressure_keeps_heartbeats_and_limits_responsive() {
        let (mut worker, mut calls, started, _cancelled) =
            start_gated_worker_with_config(with_legacy_opencode_owner).await;
        let hello = next_control_hello(&mut worker.hub).await;
        let requests: Vec<_> = (0..=RESERVATIONS)
            .map(|index| request_for_hello(&format!("slot-{index}"), index as u64 + 1, &hello))
            .collect();
        for request in &requests {
            worker
                .hub
                .send(ControlDown {
                    msg: Some(control_down::Msg::GoUsagePoll(request.clone())),
                })
                .await;
        }
        let mut active_calls = Vec::new();
        for _ in 0..RESERVATIONS {
            active_calls.push(
                tokio::time::timeout(Duration::from_secs(5), calls.recv())
                    .await
                    .expect("active named poll call")
                    .expect("exchange channel"),
            );
        }
        let heartbeat = next_control_up(&mut worker.hub, |message| {
            matches!(message.msg, Some(control_up::Msg::Heartbeat(_)))
        })
        .await;
        assert!(
            matches!(heartbeat.msg, Some(control_up::Msg::Heartbeat(_))),
            "heartbeats must continue under named load"
        );
        assert!(
            started.load(Ordering::SeqCst) == RESERVATIONS,
            "only bounded active named polls may start"
        );
        assert!(
            calls.try_recv().is_err(),
            "over-capacity named request must not start exchange"
        );
        for call in active_calls {
            send_success(call, utc("2026-12-17T12:00:00Z"), simple_usage());
        }
        let mut attempts = Vec::new();
        for _ in 0..RESERVATIONS {
            let reply = next_control_up(&mut worker.hub, |message| {
                matches!(message.msg, Some(control_up::Msg::GoUsagePollResult(_)))
            })
            .await;
            let Some(control_up::Msg::GoUsagePollResult(result)) = reply.msg else {
                panic!("named result required");
            };
            assert!(
                valid_go_usage_poll_result(&result),
                "backpressure named result must validate"
            );
            attempts.push(result.attempt);
        }
        attempts.sort_unstable();
        let expected: Vec<u64> = (1..=RESERVATIONS as u64).collect();
        assert!(attempts == expected, "over-capacity attempt must not reply");
        let sixth = request_for_hello("slot-late", 99, &hello);
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(sixth.clone())),
            })
            .await;
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::PollLimits(PollLimits {
                    provider: "opencode".into(),
                    owner_refresh: false,
                    account: String::new(),
                })),
            })
            .await;
        let sixth_call = tokio::time::timeout(Duration::from_secs(5), calls.recv())
            .await
            .expect("capacity frees for later named request")
            .expect("exchange channel");
        assert!(
            sixth_call.request == worker_request_for(&sixth),
            "released capacity must accept the next attempt"
        );
        let report = next_control_up(&mut worker.hub, |message| {
            matches!(message.msg, Some(control_up::Msg::LimitsReport(_)))
        })
        .await;
        assert!(
            matches!(report.msg, Some(control_up::Msg::LimitsReport(_))),
            "ordinary limits remain responsive under backpressure"
        );
        send_success(sixth_call, utc("2026-12-17T12:00:00Z"), simple_usage());
        let reply = next_control_up(&mut worker.hub, |message| {
            matches!(message.msg, Some(control_up::Msg::GoUsagePollResult(_)))
        })
        .await;
        let Some(control_up::Msg::GoUsagePollResult(result)) = reply.msg else {
            panic!("later named result required");
        };
        assert!(
            valid_go_usage_poll_result(&result) && result.attempt == 99,
            "later named result must be the correlated attempt"
        );
        stop_worker(worker).await;
    }

    #[tokio::test]
    async fn go_poll_lane_worker_shutdown_cancels_blocked_named_poll_without_stale_result() {
        let (mut worker, mut calls, _started, cancelled) = start_gated_worker().await;
        let hello = next_control_hello(&mut worker.hub).await;
        let request = request_for_hello(ACCOUNT, ATTEMPT, &hello);
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(request)),
            })
            .await;
        let call = tokio::time::timeout(Duration::from_secs(5), calls.recv())
            .await
            .expect("blocked named poll call")
            .expect("exchange channel");
        assert!(
            cancelled.load(Ordering::SeqCst) == 0,
            "active named poll must not be cancelled while connected"
        );
        worker.stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), worker.join)
            .await
            .expect("worker stop must finish")
            .expect("worker task")
            .expect("worker run result");
        assert!(
            cancelled.load(Ordering::SeqCst) == 1,
            "shutdown must drop the owned lane future"
        );
        assert!(
            call.release
                .send(GoPollReply {
                    correlation: call.request,
                    outcome: GoPollOutcome::Success {
                        fetched_at: utc("2026-12-17T12:00:00Z"),
                        usage: simple_usage(),
                    },
                })
                .is_err(),
            "stale result after shutdown must be rejected"
        );
        let mut saw_named = false;
        while let Ok(support::Observed::Control(message)) = worker.hub.events.try_recv() {
            if matches!(message.msg, Some(control_up::Msg::GoUsagePollResult(_))) {
                saw_named = true;
            }
        }
        assert!(!saw_named, "shutdown must not forward stale named result");
    }

    #[tokio::test]
    async fn go_poll_factory_is_not_invoked_by_worker_new_or_legacy_connection() {
        let (hub, store) = support::ProtocolHub::start(support::Behavior {
            capabilities: vec!["pilot_v1".into()],
            ..Default::default()
        })
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let data_dir = hub.config.data_dir.clone();
        let factory_calls = Arc::clone(&calls);
        let factory: NamedGoPollPollerFactory = Arc::new(move || {
            factory_calls.fetch_add(1, Ordering::SeqCst);
            GoUsagePoller::new(GoProfiles::new(data_dir.clone())).map(Arc::new)
        });
        let config = with_legacy_opencode_owner(hub.config.clone());
        let worker = Worker::new_with_go_poll_factory(config, store, factory)
            .with_limits_source(Arc::new(FixedLimitsSource));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "Worker::new must not eagerly create optional named Go poller"
        );
        let mut worker = spawn_live_worker(hub, worker).await;
        let hello = next_control_hello(&mut worker.hub).await;
        let request = request_for_hello(ACCOUNT, ATTEMPT, &hello);
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(request)),
            })
            .await;
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::PollLimits(PollLimits {
                    provider: "opencode".into(),
                    owner_refresh: false,
                    account: String::new(),
                })),
            })
            .await;
        let mut saw_named = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let support::Observed::Control(message) = worker.hub.event().await {
                    match message.msg {
                        Some(control_up::Msg::GoUsagePollResult(_)) => saw_named = true,
                        Some(control_up::Msg::LimitsReport(_)) => break,
                        _ => {}
                    }
                }
            }
        })
        .await
        .expect("legacy limits report barrier");
        assert!(!saw_named, "disabled lane must not emit a named result");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "legacy connection must not create the named Go poller"
        );
        stop_worker(worker).await;
    }

    #[tokio::test]
    async fn go_poll_factory_initializes_lazily_recovers_typed_unavailable_and_reuses_on_reconnect()
    {
        let (hub, store) = support::ProtocolHub::start(support::Behavior {
            capabilities: vec!["pilot_v1".into(), "go_usage_poll_v1".into()],
            ..Default::default()
        })
        .await;
        let calls = Arc::new(AtomicUsize::new(0));
        let data_dir = hub.config.data_dir.clone();
        let factory_calls = Arc::clone(&calls);
        let factory: NamedGoPollPollerFactory = Arc::new(move || {
            let attempt = factory_calls.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                return Err(UsageError::Unavailable);
            }
            GoUsagePoller::new(GoProfiles::new(data_dir.clone())).map(Arc::new)
        });
        let worker = Worker::new_with_go_poll_factory(hub.config.clone(), store, factory)
            .with_limits_source(Arc::new(FixedLimitsSource))
            .with_release_gates(canterlot_proto::release::ReleaseGates::tests_with_go_usage_poll());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "Worker::new must not eagerly create optional named Go poller"
        );
        let mut worker = spawn_live_worker(hub, worker).await;
        let hello = next_control_hello(&mut worker.hub).await;

        let first = request_for_hello(ACCOUNT, ATTEMPT, &hello);
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(first.clone())),
            })
            .await;
        let reply = next_control_up(&mut worker.hub, |message| {
            matches!(message.msg, Some(control_up::Msg::GoUsagePollResult(_)))
        })
        .await;
        let Some(control_up::Msg::GoUsagePollResult(result)) = reply.msg else {
            panic!("typed unavailable result required");
        };
        assert!(valid_go_usage_poll_result(&result));
        assert_result_correlation(&result, &first);
        let Some(failure) = result.failure.as_ref() else {
            panic!("client creation failure must be a typed failure");
        };
        assert!(
            failure.code == GoUsagePollFailureCode::Unavailable as i32,
            "client creation failure must map to Unavailable"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "first negotiated poll must create the poller once"
        );

        let second = request_for_hello(ACCOUNT, ATTEMPT + 1, &hello);
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(second.clone())),
            })
            .await;
        let reply = next_control_up(&mut worker.hub, |message| {
            matches!(message.msg, Some(control_up::Msg::GoUsagePollResult(_)))
        })
        .await;
        let Some(control_up::Msg::GoUsagePollResult(result)) = reply.msg else {
            panic!("retry result required");
        };
        assert!(valid_go_usage_poll_result(&result));
        assert_result_correlation(&result, &second);
        let Some(failure) = result.failure.as_ref() else {
            panic!("missing private profile must be a typed failure");
        };
        assert!(
            failure.code == GoUsagePollFailureCode::ProfileNotFound as i32,
            "failed creation must not poison later polls"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "failed init must not be cached; next negotiated poll retries"
        );

        worker.hub.fail(Status::unavailable("drop")).await;
        let hello = next_control_hello(&mut worker.hub).await;
        wait_live_again(&mut worker).await;
        assert!(
            hello.connection_id != first.connection_id,
            "reconnect must replace the authenticated connection context"
        );
        let third = request_for_hello(ACCOUNT, ATTEMPT + 2, &hello);
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(third.clone())),
            })
            .await;
        let reply = next_control_up(&mut worker.hub, |message| {
            matches!(message.msg, Some(control_up::Msg::GoUsagePollResult(_)))
        })
        .await;
        let Some(control_up::Msg::GoUsagePollResult(result)) = reply.msg else {
            panic!("reconnected result required");
        };
        assert!(valid_go_usage_poll_result(&result));
        assert_result_correlation(&result, &third);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "reconnect must reuse the shared poller without creating another"
        );
        stop_worker(worker).await;
    }

    #[tokio::test]
    async fn go_poll_lane_worker_reconnect_drops_old_future_and_never_forwards_stale_result() {
        let (mut worker, mut calls, _started, cancelled) = start_gated_worker().await;
        let hello = next_control_hello(&mut worker.hub).await;
        let first = request_for_hello(ACCOUNT, ATTEMPT, &hello);
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(first)),
            })
            .await;
        let stale_call = tokio::time::timeout(Duration::from_secs(5), calls.recv())
            .await
            .expect("blocked named poll call")
            .expect("exchange channel");
        worker.hub.fail(Status::unavailable("drop")).await;
        let fresh_hello = next_control_hello(&mut worker.hub).await;
        wait_live_again(&mut worker).await;
        assert!(
            cancelled.load(Ordering::SeqCst) == 1,
            "reconnect must drop the old lane future"
        );
        assert!(
            stale_call
                .release
                .send(GoPollReply {
                    correlation: stale_call.request,
                    outcome: GoPollOutcome::Success {
                        fetched_at: utc("2026-12-17T12:00:00Z"),
                        usage: simple_usage(),
                    },
                })
                .is_err(),
            "stale result after reconnect must be rejected"
        );
        let next = request_for_hello(ACCOUNT, ATTEMPT + 1, &fresh_hello);
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(next.clone())),
            })
            .await;
        let call = tokio::time::timeout(Duration::from_secs(5), calls.recv())
            .await
            .expect("fresh named poll call")
            .expect("exchange channel");
        assert!(
            call.request == worker_request_for(&next),
            "fresh connection must pin its own request context"
        );
        send_success(call, utc("2026-12-17T12:00:00Z"), simple_usage());
        let reply = next_control_up(&mut worker.hub, |message| {
            matches!(message.msg, Some(control_up::Msg::GoUsagePollResult(_)))
        })
        .await;
        let Some(control_up::Msg::GoUsagePollResult(result)) = reply.msg else {
            panic!("fresh named result required");
        };
        assert!(valid_go_usage_poll_result(&result));
        assert_result_correlation(&result, &next);
        assert!(
            fresh_hello.connection_id != hello.connection_id,
            "new control connection must have a new connection id"
        );
        stop_worker(worker).await;
    }
}

mod legacy_go_suppression_tests {
    use super::support;
    use crate::config::{ClaudeCodeConfig, OpenCodeConfig};
    use crate::machine::go_poll::{GoPollOutcome, GoPollReply, PollFailure};
    use crate::machine::limits::{LimitsFetch, LimitsSource};
    use crate::session::go_poll::NamedGoPollStart;
    use crate::session::{SessionState, Worker, WorkerError};
    use canterlot_proto::release::ReleaseGates;
    use canterlot_proto::worker::v1::{
        ControlDown, GoLegacyAccount, GoLegacySuppression, GoUsagePoll, LimitObservation,
        PollLimits, StreamKind, control_down, control_up,
    };
    use std::{path::PathBuf, sync::Arc, time::Duration};
    use tokio::sync::{mpsc, watch};

    type Call = (String, bool, bool);

    struct SpySource {
        calls: mpsc::UnboundedSender<Call>,
        gate: Arc<tokio::sync::Mutex<()>>,
    }

    #[async_trait::async_trait]
    impl LimitsSource for SpySource {
        async fn poll(&self, provider: &str) -> Vec<LimitObservation> {
            let _ = self.calls.send((provider.to_owned(), false, false));
            Vec::new()
        }

        async fn poll_report(&self, provider: &str, idle: bool) -> LimitsFetch {
            let _ = self.calls.send((provider.to_owned(), idle, false));
            let _guard = self.gate.lock().await;
            LimitsFetch::default()
        }

        async fn poll_refresh(&self, provider: &str) -> LimitsFetch {
            let _ = self.calls.send((provider.to_owned(), false, true));
            let _guard = self.gate.lock().await;
            LimitsFetch::default()
        }
    }

    struct RunningWorker {
        hub: support::ProtocolHub,
        state: watch::Receiver<SessionState>,
        stop: watch::Sender<bool>,
        join: tokio::task::JoinHandle<Result<(), WorkerError>>,
    }

    #[derive(Clone, Copy)]
    enum ReleaseMode {
        GoUsagePollSeam,
        OffSeam,
        Release,
    }

    async fn live_worker(
        capabilities: Vec<String>,
        mode: ReleaseMode,
    ) -> (
        RunningWorker,
        mpsc::UnboundedReceiver<Call>,
        Arc<tokio::sync::Mutex<()>>,
        watch::Receiver<Option<bool>>,
    ) {
        live_worker_with_start(capabilities, mode, None).await
    }

    async fn live_worker_with_start(
        capabilities: Vec<String>,
        mode: ReleaseMode,
        poll_start: Option<NamedGoPollStart>,
    ) -> (
        RunningWorker,
        mpsc::UnboundedReceiver<Call>,
        Arc<tokio::sync::Mutex<()>>,
        watch::Receiver<Option<bool>>,
    ) {
        let (hub, store) = support::ProtocolHub::start(support::Behavior {
            capabilities,
            ..Default::default()
        })
        .await;
        // Реестр проверяет также родителя хранилища. При umask 0002 временный
        // каталог стенда по умолчанию доступен группе для записи.
        super::make_writable(hub.config.data_dir.parent().unwrap());
        launch(hub, store, mode, poll_start).await
    }

    async fn launch(
        hub: support::ProtocolHub,
        store: crate::store::WorkerStore,
        mode: ReleaseMode,
        poll_start: Option<NamedGoPollStart>,
    ) -> (
        RunningWorker,
        mpsc::UnboundedReceiver<Call>,
        Arc<tokio::sync::Mutex<()>>,
        watch::Receiver<Option<bool>>,
    ) {
        let (calls_tx, calls_rx) = mpsc::unbounded_channel();
        let (status_tx, status_rx) = watch::channel(None);
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        let source = Arc::new(SpySource {
            calls: calls_tx,
            gate: Arc::clone(&gate),
        });
        let mut config = hub.config.clone();
        config.opencode = Some(OpenCodeConfig {
            executable: PathBuf::from("/bin/false"),
            account: "legacy-a".into(),
            ..Default::default()
        });
        config.claude_code = Some(ClaudeCodeConfig {
            account: "legacy-a".into(),
            ..Default::default()
        });
        if matches!(mode, ReleaseMode::GoUsagePollSeam) {
            crate::go_profiles::GoProfiles::new(config.data_dir.clone())
                .create(
                    "legacy-a",
                    &["pi".to_owned()],
                    true,
                    true,
                    b"synthetic-local-profile-key-0000000000",
                )
                .expect("synthetic local profile");
        }
        let mut worker = Worker::new(config, store)
            .with_limits_source(source)
            .with_legacy_go_status_watch(status_tx);
        if let Some(start) = poll_start {
            worker.go_poll_test_start = Some(start);
        }
        worker = match mode {
            ReleaseMode::GoUsagePollSeam => {
                worker.with_release_gates(ReleaseGates::tests_with_go_usage_poll())
            }
            ReleaseMode::OffSeam => worker.with_release_gates(ReleaseGates::tests_with_go_off()),
            ReleaseMode::Release => worker,
        };
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        tokio::time::timeout(Duration::from_secs(10), async {
            while *state.borrow_and_update() != SessionState::Live {
                state.changed().await.expect("session state channel");
            }
        })
        .await
        .expect("worker must become live");
        (
            RunningWorker {
                hub,
                state,
                stop,
                join,
            },
            calls_rx,
            gate,
            status_rx,
        )
    }

    async fn next_hello(hub: &mut support::ProtocolHub) -> canterlot_proto::worker::v1::Hello {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let support::Observed::Hello(hello, _) = hub.event().await
                    && hello.stream_kind == StreamKind::Control as i32
                {
                    return hello;
                }
            }
        })
        .await
        .expect("control hello event")
    }

    async fn wait_live(worker: &mut RunningWorker) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while *worker.state.borrow_and_update() != SessionState::Live {
                worker.state.changed().await.expect("session state channel");
            }
        })
        .await
        .expect("worker must become live again");
    }

    async fn stop(worker: RunningWorker) {
        worker.stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), worker.join)
            .await
            .expect("worker stop must finish")
            .expect("worker task")
            .expect("worker run result");
    }

    async fn send_status(hub: &support::ProtocolHub, account: &str, suppressed: bool) {
        hub.send(ControlDown {
            msg: Some(control_down::Msg::GoLegacySuppression(
                GoLegacySuppression {
                    account: account.into(),
                    suppressed,
                },
            )),
        })
        .await;
    }

    async fn expect_announcement(
        hub: &mut support::ProtocolHub,
        expected: &str,
        interrupted: &str,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let support::Observed::Control(message) = hub.event().await
                    && let Some(control_up::Msg::GoLegacyAccount(GoLegacyAccount {
                        account,
                        interrupted_account,
                    })) = message.msg
                {
                    assert_eq!(account, expected);
                    assert_eq!(interrupted_account, interrupted);
                    break;
                }
            }
        })
        .await
        .expect("worker must announce its local legacy opencode account");
    }

    async fn send_poll(hub: &support::ProtocolHub, provider: &str, account: &str) {
        hub.send(ControlDown {
            msg: Some(control_down::Msg::PollLimits(PollLimits {
                provider: provider.into(),
                owner_refresh: false,
                account: account.into(),
            })),
        })
        .await;
    }

    async fn next_call(calls: &mut mpsc::UnboundedReceiver<Call>) -> Call {
        tokio::time::timeout(Duration::from_secs(5), calls.recv())
            .await
            .expect("limits source call in time")
            .expect("limits source channel")
    }

    async fn wait_status(status: &mut watch::Receiver<Option<bool>>, expected: bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            status
                .wait_for(|value| *value == Some(expected))
                .await
                .expect("legacy status watch open")
        })
        .await
        .unwrap_or_else(|_| panic!("legacy status {expected} was not delivered"));
    }

    fn counted_start() -> (NamedGoPollStart, mpsc::UnboundedReceiver<()>) {
        let (started, received) = mpsc::unbounded_channel();
        let start: NamedGoPollStart = Arc::new(move |request| {
            let _ = started.send(());
            Box::pin(async move {
                GoPollReply {
                    correlation: request,
                    outcome: GoPollOutcome::Failure(PollFailure::Unavailable),
                }
            })
        });
        (start, received)
    }

    fn both_caps() -> Vec<String> {
        vec![
            "pilot_v1".into(),
            "go_usage_poll_v1".into(),
            "go_legacy_suppression_v1".into(),
        ]
    }

    #[tokio::test]
    async fn local_named_profile_without_committed_lifecycle_does_not_suppress_legacy() {
        let (mut worker, mut calls, _gate, _status) =
            live_worker(both_caps(), ReleaseMode::GoUsagePollSeam).await;
        let _ = next_hello(&mut worker.hub).await;
        send_status(&worker.hub, "legacy-a", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "opencode");
        stop(worker).await;
    }

    #[tokio::test]
    async fn before_first_status_legacy_opencode_waits_and_allowing_status_releases_it() {
        let (mut worker, mut calls, _gate, _status) =
            live_worker(both_caps(), ReleaseMode::GoUsagePollSeam).await;
        let hello = next_hello(&mut worker.hub).await;
        assert!(
            hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == "go_usage_poll_v1"),
            "release seam must advertise named poll"
        );
        assert!(
            hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == "go_legacy_suppression_v1"),
            "release seam must advertise legacy suppression sync"
        );
        expect_announcement(&mut worker.hub, "legacy-a", "").await;

        // Before the authoritative status only legacy opencode is held back.
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        send_poll(&worker.hub, "claude", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "claude");

        send_status(&worker.hub, "legacy-a", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "opencode");
        stop(worker).await;
    }

    #[tokio::test]
    async fn status_suppresses_local_account_only_and_keeps_other_provider() {
        let (mut worker, mut calls, _gate, _status) =
            live_worker(both_caps(), ReleaseMode::GoUsagePollSeam).await;
        let _ = next_hello(&mut worker.hub).await;
        // A fresh named B or unrelated pairs leave legacy A allowed via an explicit false status.
        send_status(&worker.hub, "legacy-a", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "opencode");

        send_status(&worker.hub, "legacy-a", true).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        send_poll(&worker.hub, "claude", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "claude");
        stop(worker).await;
    }

    #[tokio::test]
    async fn stale_false_and_malformed_status_cannot_reopen_suppressed_pair() {
        let (mut worker, mut calls, _gate, _status) =
            live_worker(both_caps(), ReleaseMode::GoUsagePollSeam).await;
        let _ = next_hello(&mut worker.hub).await;
        send_status(&worker.hub, "legacy-a", true).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        send_poll(&worker.hub, "claude", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "claude");

        // Stale pre-confirmation replay inside the same connection cannot reopen.
        send_status(&worker.hub, "legacy-a", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        send_poll(&worker.hub, "claude", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "claude");

        // Malformed status after suppression stays closed too.
        send_status(&worker.hub, "Bad", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        send_poll(&worker.hub, "claude", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "claude");
        stop(worker).await;
    }

    #[tokio::test]
    async fn status_rechecks_queued_poll_before_starting_legacy_invocation() {
        let (mut worker, mut calls, gate, mut status) =
            live_worker(both_caps(), ReleaseMode::GoUsagePollSeam).await;
        let _ = next_hello(&mut worker.hub).await;
        send_status(&worker.hub, "legacy-a", false).await;
        wait_status(&mut status, false).await;

        let held = gate.lock().await;
        send_poll(&worker.hub, "claude", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "claude");
        // While the first provider blocks in flight, opencode waits in the queue.
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        send_status(&worker.hub, "legacy-a", true).await;
        wait_status(&mut status, true).await;
        drop(held);
        send_poll(&worker.hub, "claude", "legacy-a").await;
        assert_eq!(
            next_call(&mut calls).await.0,
            "claude",
            "queued legacy opencode must be dropped when suppression arrives first"
        );
        stop(worker).await;
    }

    #[tokio::test]
    async fn direct_poll_waits_for_legacy_drain() {
        use canterlot_proto::{
            limits::CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1,
            worker::v1::{GoLegacyDrain, GoUsagePollFailureCode},
        };

        let (start, mut started) = counted_start();
        let mut caps = both_caps();
        caps.push(CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1.into());
        let (mut worker, mut calls, gate, mut status) =
            live_worker_with_start(caps, ReleaseMode::GoUsagePollSeam, Some(start)).await;
        let hello = next_hello(&mut worker.hub).await;
        assert!(
            hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1)
        );
        send_status(&worker.hub, "legacy-a", false).await;
        wait_status(&mut status, false).await;

        let held = gate.lock().await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "opencode");
        for _ in 0..8 {
            send_poll(&worker.hub, "opencode", "legacy-a").await;
        }
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::PollLimits(PollLimits {
                    provider: "claude".into(),
                    owner_refresh: true,
                    account: "legacy-a".into(),
                })),
            })
            .await;
        assert_eq!(next_call(&mut calls).await, ("claude".into(), false, true));
        let drain = GoLegacyDrain {
            inspected_fence: String::new(),
            machine_shutdown: false,
            account: "legacy-a".into(),
            connection_id: hello.connection_id.clone(),
            request_id: uuid::Uuid::now_v7().to_string(),
        };
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoLegacyDrain(drain.clone())),
            })
            .await;
        wait_status(&mut status, true).await;

        let mut poll = GoUsagePoll {
            account: "legacy-a".into(),
            profile_id: "00000000-0000-4a00-8000-000000000005".into(),
            binding_revision: "00000000-0000-4000-8000-000000000006".into(),
            attempt: 7,
            restore_generation: hello.restore_generation,
            connection_id: hello.connection_id,
        };
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(poll.clone())),
            })
            .await;
        let busy = next_direct_result(&mut worker.hub).await;
        assert_poll_reply(&poll, &busy);
        assert_eq!(
            busy.failure.expect("busy reply").code,
            GoUsagePollFailureCode::Busy as i32
        );
        assert!(
            started.try_recv().is_err(),
            "direct source started before drain"
        );

        let sibling = GoUsagePoll {
            account: "sibling".into(),
            ..poll.clone()
        };
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(sibling.clone())),
            })
            .await;
        let reply = next_direct_result(&mut worker.hub).await;
        assert_poll_reply(&sibling, &reply);
        assert_eq!(
            reply.failure.expect("fake direct result").code,
            GoUsagePollFailureCode::Unavailable as i32
        );
        assert_eq!(
            started.try_recv(),
            Ok(()),
            "the sibling starts before legacy drain completes"
        );
        drop(held);
        let ack = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let support::Observed::Control(message) = worker.hub.event().await
                    && let Some(control_up::Msg::GoLegacySuppressionAck(ack)) = message.msg
                {
                    break ack;
                }
            }
        })
        .await
        .expect("ACK after legacy source completes");
        assert_eq!(ack.request, Some(drain));
        assert!(
            calls.try_recv().is_err(),
            "queued legacy refresh survived suppression"
        );

        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(poll.clone())),
            })
            .await;
        poll.attempt += 1;
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(poll.clone())),
            })
            .await;
        let completed = next_direct_result(&mut worker.hub).await;
        assert_poll_reply(&poll, &completed);
        assert_eq!(
            completed.failure.expect("fake direct result").code,
            GoUsagePollFailureCode::Unavailable as i32
        );
        assert_eq!(started.try_recv(), Ok(()), "one post-drain direct start");
        assert!(
            started.try_recv().is_err(),
            "replayed rejected attempt reached the direct source"
        );
        stop(worker).await;
    }

    async fn next_direct_result(
        hub: &mut support::ProtocolHub,
    ) -> canterlot_proto::worker::v1::GoUsagePollResult {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let support::Observed::Control(message) = hub.event().await {
                    match message.msg {
                        Some(control_up::Msg::GoUsagePollResult(result)) => break result,
                        Some(control_up::Msg::GoLegacySuppressionAck(_)) => {
                            panic!("unexpected drain ACK before direct reply")
                        }
                        _ => {}
                    }
                }
            }
        })
        .await
        .expect("direct reply must arrive")
    }

    fn assert_poll_reply(
        poll: &GoUsagePoll,
        result: &canterlot_proto::worker::v1::GoUsagePollResult,
    ) {
        assert_eq!(result.account, poll.account);
        assert_eq!(result.profile_id, poll.profile_id);
        assert_eq!(result.binding_revision, poll.binding_revision);
        assert_eq!(result.attempt, poll.attempt);
        assert_eq!(result.restore_generation, poll.restore_generation);
        assert_eq!(result.connection_id, poll.connection_id);
    }

    #[tokio::test]
    async fn retired_machine_never_starts_legacy_reader_after_restart() {
        use crate::session::{PollKind, legacy_go_poll};

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("legacy-go-retired"), "closed").unwrap();
        let (calls, received) = mpsc::unbounded_channel();
        let source = Arc::new(SpySource {
            calls,
            gate: Arc::new(tokio::sync::Mutex::new(())),
        });
        for (account, kind) in [
            ("owner", PollKind::Idle),
            ("other", PollKind::Hub),
            ("main", PollKind::OwnerRefresh),
        ] {
            legacy_go_poll(
                root.path().into(),
                account.into(),
                source.clone(),
                kind,
                watch::channel(false).1,
            )
            .await;
        }
        assert!(
            received.is_empty(),
            "retired machine invoked a legacy reader"
        );
    }

    fn shutdown_caps() -> Vec<String> {
        use canterlot_proto::limits::{
            CAPABILITY_GO_LEGACY_SHUTDOWN_V1, CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1,
        };
        let mut caps = both_caps();
        caps.extend([
            CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1.into(),
            CAPABILITY_GO_LEGACY_SHUTDOWN_V1.into(),
        ]);
        caps
    }

    fn assert_private_marker(path: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let mode = path.metadata().unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600, "{path:?} has mode {mode:04o}");
    }

    #[tokio::test]
    async fn orderly_shutdown_finishes_the_active_legacy_read() {
        let (mut worker, mut calls, gate, _) =
            live_worker(shutdown_caps(), ReleaseMode::Release).await;
        let _ = next_hello(&mut worker.hub).await;
        let held = gate.lock().await;
        send_status(&worker.hub, "legacy-a", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "opencode");
        let marker = worker.hub.config.data_dir.join("legacy-go-in-flight");
        assert_private_marker(&marker);
        worker.stop.send_replace(true);
        worker
            .state
            .wait_for(|s| *s == SessionState::Disconnected)
            .await
            .unwrap();
        drop(held);
        worker.join.await.unwrap().unwrap();
        assert!(!marker.exists(), "shutdown abandoned a completable read");
    }

    #[tokio::test]
    async fn interrupted_legacy_read_allows_only_a_machine_fence_after_restart() {
        use canterlot_proto::worker::v1::{GoLegacyDrain, GoUsagePollFailureCode};
        let (mut worker, mut calls, gate, _) =
            live_worker(shutdown_caps(), ReleaseMode::Release).await;
        let _ = next_hello(&mut worker.hub).await;
        let held = gate.lock().await;
        send_status(&worker.hub, "legacy-a", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "opencode");
        let marker = worker.hub.config.data_dir.join("legacy-go-in-flight");
        worker.stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(12), worker.join)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(held);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "legacy-a");

        let store = crate::store::WorkerStore::open(&worker.hub.config.data_dir).unwrap();
        let (start, mut starts) = counted_start();
        let (mut worker, calls, _, mut status) =
            launch(worker.hub, store, ReleaseMode::GoUsagePollSeam, Some(start)).await;
        let hello = next_hello(&mut worker.hub).await;
        expect_announcement(&mut worker.hub, "legacy-a", "legacy-a").await;
        let request = GoLegacyDrain {
            inspected_fence: String::new(),
            machine_shutdown: false,
            account: "legacy-a".into(),
            connection_id: hello.connection_id.clone(),
            request_id: uuid::Uuid::now_v7().to_string(),
        };
        let poll = GoUsagePoll {
            account: "legacy-a".into(),
            profile_id: uuid::Uuid::new_v4().to_string(),
            binding_revision: uuid::Uuid::new_v4().to_string(),
            attempt: 7,
            restore_generation: hello.restore_generation,
            connection_id: hello.connection_id,
        };
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoLegacyDrain(request.clone())),
            })
            .await;
        wait_status(&mut status, true).await;
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(poll.clone())),
            })
            .await;
        let result = next_direct_result(&mut worker.hub).await;
        assert_eq!(
            result.failure.unwrap().code,
            GoUsagePollFailureCode::Busy as i32
        );
        assert!(starts.try_recv().is_err());

        let shutdown = GoLegacyDrain {
            machine_shutdown: true,
            request_id: uuid::Uuid::now_v7().to_string(),
            ..request
        };
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoLegacyDrain(shutdown.clone())),
            })
            .await;
        let ack = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let support::Observed::Control(message) = worker.hub.event().await
                    && let Some(control_up::Msg::GoLegacySuppressionAck(ack)) = message.msg
                {
                    break ack;
                }
            }
        })
        .await
        .expect("durable machine fence withheld after interrupted read");
        assert_eq!(ack.request, Some(shutdown.clone()));
        assert!(uuid::Uuid::parse_str(&ack.worker_fence).is_ok());
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(GoUsagePoll {
                    attempt: 8,
                    ..poll.clone()
                })),
            })
            .await;
        let result = next_direct_result(&mut worker.hub).await;
        assert_eq!(
            result.failure.unwrap().code,
            GoUsagePollFailureCode::Busy as i32
        );
        assert!(starts.try_recv().is_err());
        let raw =
            std::fs::read_to_string(worker.hub.config.data_dir.join("legacy-go-retired")).unwrap();
        assert_ne!(raw, ack.worker_fence);
        for (attempt, inspected_fence, allowed) in
            [(9, raw, false), (10, ack.worker_fence.clone(), true)]
        {
            let inspection = GoLegacyDrain {
                inspected_fence,
                request_id: uuid::Uuid::now_v7().to_string(),
                ..shutdown.clone()
            };
            worker
                .hub
                .send(ControlDown {
                    msg: Some(control_down::Msg::GoLegacyDrain(inspection.clone())),
                })
                .await;
            loop {
                if let support::Observed::Control(message) = worker.hub.event().await
                    && let Some(control_up::Msg::GoLegacySuppressionAck(receipt)) = message.msg
                {
                    assert_eq!(receipt.worker_fence, ack.worker_fence);
                    assert_eq!(receipt.request, Some(inspection));
                    break;
                }
            }
            worker
                .hub
                .send(ControlDown {
                    msg: Some(control_down::Msg::GoUsagePoll(GoUsagePoll {
                        attempt,
                        ..poll.clone()
                    })),
                })
                .await;
            let result = next_direct_result(&mut worker.hub).await;
            assert_eq!(
                result.failure.unwrap().code,
                if allowed {
                    GoUsagePollFailureCode::Unavailable
                } else {
                    GoUsagePollFailureCode::Busy
                } as i32
            );
            assert_eq!(starts.try_recv().is_ok(), allowed);
        }
        assert!(calls.is_empty());
        assert_eq!(std::fs::read_to_string(marker).unwrap(), "legacy-a");
        stop(worker).await;
    }

    #[tokio::test]
    async fn machine_shutdown_drains_and_survives_reconnect() {
        check_machine_shutdown(ReleaseMode::Release).await;
    }

    #[tokio::test]
    async fn machine_shutdown_blocks_sibling_until_live_read_finishes() {
        check_machine_shutdown(ReleaseMode::GoUsagePollSeam).await;
    }

    async fn check_machine_shutdown(mode: ReleaseMode) {
        use canterlot_proto::{
            limits::{CAPABILITY_GO_LEGACY_SHUTDOWN_V1, CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1},
            worker::v1::GoLegacyDrain,
        };
        let mut caps = both_caps();
        caps.extend([
            CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1.into(),
            CAPABILITY_GO_LEGACY_SHUTDOWN_V1.into(),
        ]);
        let (start, mut starts) = counted_start();
        let direct = matches!(mode, ReleaseMode::GoUsagePollSeam);
        let (mut worker, mut calls, gate, mut status) =
            live_worker_with_start(caps, mode, direct.then_some(start)).await;
        let hello = next_hello(&mut worker.hub).await;
        assert!(
            hello
                .optional_capabilities
                .iter()
                .any(|c| c == CAPABILITY_GO_LEGACY_SHUTDOWN_V1)
        );
        send_status(&worker.hub, "legacy-a", false).await;
        let held = gate.lock().await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "opencode");
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        let request = GoLegacyDrain {
            inspected_fence: String::new(),
            machine_shutdown: true,
            account: "legacy-a".into(),
            connection_id: hello.connection_id.clone(),
            request_id: uuid::Uuid::now_v7().to_string(),
        };
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoLegacyDrain(request.clone())),
            })
            .await;
        wait_status(&mut status, true).await;
        let marker = worker.hub.config.data_dir.join("legacy-go-retired");
        let fence = std::fs::read_to_string(&marker).unwrap();
        assert!(uuid::Uuid::parse_str(&fence).is_ok());
        if direct {
            worker
                .hub
                .send(ControlDown {
                    msg: Some(control_down::Msg::GoUsagePoll(GoUsagePoll {
                        account: "sibling".into(),
                        profile_id: uuid::Uuid::new_v4().to_string(),
                        binding_revision: uuid::Uuid::new_v4().to_string(),
                        attempt: 1,
                        restore_generation: hello.restore_generation,
                        connection_id: hello.connection_id,
                    })),
                })
                .await;
            assert_eq!(
                next_direct_result(&mut worker.hub)
                    .await
                    .failure
                    .unwrap()
                    .code,
                canterlot_proto::worker::v1::GoUsagePollFailureCode::Busy as i32
            );
            assert!(starts.try_recv().is_err());
        }
        drop(held);
        let ack = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let support::Observed::Control(message) = worker.hub.event().await
                    && let Some(control_up::Msg::GoLegacySuppressionAck(ack)) = message.msg
                {
                    break ack;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(ack.request, Some(request));
        assert_eq!(ack.worker_fence, fence);
        assert_private_marker(&marker);
        worker.hub.fail(tonic::Status::unavailable("drop")).await;
        let _ = next_hello(&mut worker.hub).await;
        wait_live(&mut worker).await;
        send_status(&worker.hub, "legacy-a", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        send_poll(&worker.hub, "claude", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "claude");
        assert_eq!(std::fs::read_to_string(marker).unwrap(), fence);
        stop(worker).await;
    }

    fn write_interrupted_marker(path: &std::path::Path) {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .write_all(b"legacy-a")
            .unwrap();
    }

    #[test]
    fn group_writable_markers_are_rejected_without_repair() {
        use crate::session::{
            LEGACY_GO_IN_FLIGHT, LEGACY_GO_RETIRED, LegacyGoUncertain as Evidence,
        };
        use std::{fs, os::unix::fs::PermissionsExt};

        let fence = uuid::Uuid::now_v7().to_string();
        for (name, value) in [
            (LEGACY_GO_RETIRED, fence.as_str()),
            (LEGACY_GO_IN_FLIGHT, "legacy-a"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let dir = root.path();
            let path = dir.join(name);
            fs::write(&path, value).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
            let evidence = Evidence::load(dir);
            if name == LEGACY_GO_IN_FLIGHT {
                assert!(matches!(evidence, Some(Evidence::Unknown)));
            }
            assert!(Evidence::fence(dir, evidence.as_ref()).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), value);
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o664);
        }
    }

    #[test]
    fn restart_marker_fences_only_the_recorded_legacy_account() {
        use crate::session::{LEGACY_GO_IN_FLIGHT, LegacyGoUncertain};

        let root = tempfile::tempdir().unwrap();
        assert!(LegacyGoUncertain::load(root.path()).is_none());
        let marker = root.path().join(LEGACY_GO_IN_FLIGHT);
        write_interrupted_marker(&marker);
        let recovered = LegacyGoUncertain::load(root.path()).expect("interrupted legacy work");
        assert!(recovered.concerns("legacy-a"));
        assert!(!recovered.concerns("sibling"));
        std::fs::write(&marker, "").unwrap();
        let uncertain = LegacyGoUncertain::load(root.path()).expect("unreadable exposure scope");
        assert!(uncertain.concerns("legacy-a"));
        assert!(uncertain.concerns("sibling"));
    }

    #[test]
    fn interrupted_receipt_is_specific_to_an_intact_marker() {
        use crate::session::{LEGACY_GO_IN_FLIGHT, LegacyGoUncertain as Evidence};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let marker = dir.join(LEGACY_GO_IN_FLIGHT);
        write_interrupted_marker(&marker);
        let observed = Evidence::load(dir).unwrap();
        let first = Evidence::fence(dir, Some(&observed)).unwrap();
        assert_eq!(
            first,
            Evidence::fence(dir, Evidence::load(dir).as_ref()).unwrap()
        );
        std::fs::rename(&marker, dir.join("old")).unwrap();
        write_interrupted_marker(&marker);
        assert!(Evidence::fence(dir, Some(&observed)).is_err());
        assert_ne!(
            first,
            Evidence::fence(dir, Evidence::load(dir).as_ref()).unwrap()
        );
        std::fs::hard_link(&marker, dir.join("alias")).unwrap();
        assert!(Evidence::fence(dir, Evidence::load(dir).as_ref()).is_err());
        std::fs::rename(&marker, dir.join("linked")).unwrap();
        std::os::unix::fs::symlink(dir.join("missing"), &marker).unwrap();
        assert!(matches!(Evidence::load(dir), Some(Evidence::Unknown)));
    }

    #[tokio::test]
    async fn malformed_status_after_allowing_fails_closed_until_valid_sync() {
        let (mut worker, mut calls, _gate, _status) =
            live_worker(both_caps(), ReleaseMode::GoUsagePollSeam).await;
        let _ = next_hello(&mut worker.hub).await;
        send_status(&worker.hub, "legacy-a", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "opencode");

        // Malformed account name closes opencode until a valid targeted status arrives.
        send_status(&worker.hub, "Bad", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        send_poll(&worker.hub, "claude", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "claude");

        // A mismatched valid name is also fail-closed, not an implicit allow.
        send_status(&worker.hub, "legacy-b", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        send_poll(&worker.hub, "claude", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "claude");

        send_status(&worker.hub, "legacy-a", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "opencode");
        stop(worker).await;
    }

    #[tokio::test]
    async fn reconnect_requires_fresh_status_before_legacy_opencode_can_start() {
        let (mut worker, mut calls, _gate, _status) =
            live_worker(both_caps(), ReleaseMode::GoUsagePollSeam).await;
        let _ = next_hello(&mut worker.hub).await;
        send_status(&worker.hub, "legacy-a", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "opencode");

        worker.hub.fail(tonic::Status::unavailable("drop")).await;
        let _ = next_hello(&mut worker.hub).await;
        wait_live(&mut worker).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        send_poll(&worker.hub, "claude", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "claude");
        send_status(&worker.hub, "legacy-a", false).await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "opencode");
        stop(worker).await;
    }

    #[tokio::test]
    async fn old_hub_refusal_keeps_legacy_and_does_not_enable_named_poll() {
        let (start, mut started) = counted_start();
        let (mut worker, mut calls, _gate, _status) = live_worker_with_start(
            vec!["pilot_v1".into()],
            ReleaseMode::GoUsagePollSeam,
            Some(start),
        )
        .await;
        let hello = next_hello(&mut worker.hub).await;
        assert!(
            hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == "go_usage_poll_v1"),
            "worker still offers capability under its release seam"
        );
        let poll = GoUsagePoll {
            account: "legacy-a".into(),
            profile_id: "00000000-0000-4a00-8000-000000000005".into(),
            binding_revision: "00000000-0000-4000-8000-000000000006".into(),
            attempt: 7,
            restore_generation: hello.restore_generation.clone(),
            connection_id: hello.connection_id.clone(),
        };
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(poll)),
            })
            .await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "opencode");
        assert!(
            started.try_recv().is_err(),
            "hub refusal must not start the named poll lane even when worker offered it"
        );
        stop(worker).await;
    }

    #[tokio::test]
    async fn go_off_seam_does_not_offer_or_enable_negotiated_paths() {
        let (start, mut started) = counted_start();
        let (mut worker, mut calls, _gate, _status) =
            live_worker_with_start(both_caps(), ReleaseMode::OffSeam, Some(start)).await;
        let hello = next_hello(&mut worker.hub).await;
        let poll = GoUsagePoll {
            account: "legacy-a".into(),
            profile_id: "00000000-0000-4a00-8000-000000000005".into(),
            binding_revision: "00000000-0000-4000-8000-000000000006".into(),
            attempt: 7,
            restore_generation: hello.restore_generation.clone(),
            connection_id: hello.connection_id.clone(),
        };
        assert!(
            !hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == "go_usage_poll_v1"),
            "explicit off seam must not advertise named poll"
        );
        assert!(
            !hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == "go_legacy_suppression_v1"),
            "explicit off seam must not advertise suppression sync"
        );
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(poll)),
            })
            .await;
        send_poll(&worker.hub, "opencode", "legacy-a").await;
        assert_eq!(next_call(&mut calls).await.0, "opencode");
        assert!(
            started.try_recv().is_err(),
            "explicit off seam must keep the named poll lane off even if a peer accepts it"
        );
        stop(worker).await;
    }

    #[tokio::test]
    async fn release_default_offers_and_enables_negotiated_paths() {
        let (start, mut started) = counted_start();
        let (mut worker, _calls, _gate, _status) =
            live_worker_with_start(both_caps(), ReleaseMode::Release, Some(start)).await;
        let hello = next_hello(&mut worker.hub).await;
        assert!(
            hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == "go_usage_poll_v1"),
            "release default must advertise named poll"
        );
        assert!(
            hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == "go_legacy_suppression_v1"),
            "release default must advertise suppression sync"
        );
        let poll = GoUsagePoll {
            account: "legacy-a".into(),
            profile_id: "00000000-0000-4a00-8000-000000000005".into(),
            binding_revision: "00000000-0000-4000-8000-000000000006".into(),
            attempt: 7,
            restore_generation: hello.restore_generation.clone(),
            connection_id: hello.connection_id.clone(),
        };
        worker
            .hub
            .send(ControlDown {
                msg: Some(control_down::Msg::GoUsagePoll(poll)),
            })
            .await;
        tokio::time::timeout(Duration::from_secs(5), started.recv())
            .await
            .expect("release default must start the named poll lane")
            .expect("named poll start channel stays open");
        stop(worker).await;
    }

    #[tokio::test]
    async fn pi_only_worker_offers_named_poll_without_opencode_table() {
        let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
            capabilities: vec!["pilot_v1".into(), "go_usage_poll_v1".into()],
            ..Default::default()
        })
        .await;
        let mut config = hub.config.clone();
        config.pi = Some(crate::config::PiConfig {
            executable: PathBuf::from("/bin/false"),
            ..Default::default()
        });
        let worker =
            Worker::new(config, store).with_release_gates(ReleaseGates::tests_with_go_usage_poll());
        let mut state = worker.state();
        let (stop_tx, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        tokio::time::timeout(Duration::from_secs(10), async {
            while *state.borrow_and_update() != SessionState::Live {
                state.changed().await.expect("session state channel");
            }
        })
        .await
        .expect("pi-only worker must become live");
        let hello = next_hello(&mut hub).await;
        assert!(
            hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == "go_usage_poll_v1"),
            "Pi-only worker advertises named Go poll"
        );
        stop_tx.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), join)
            .await
            .expect("worker stop must finish")
            .expect("worker task")
            .expect("worker run result");
    }
}

mod named_go_replay_tests {
    use super::support;
    use crate::session::{SessionState, Worker};
    use crate::store::{
        Accept, NamedGoLocalOptInAuthorized, NamedGoLocalOptInOutcome, WorkerStore,
    };
    use canterlot_proto::release::ReleaseGates;
    use canterlot_proto::worker::v1::{
        Command, ContentBlock, ControlDown, DeliverInput, GoExecutionBinding, GoInput, GoPricing,
        NamedGoCommandOutcomeKind, SettingsOverride, TextBlock, command, content_block,
        control_down, control_up,
    };
    use std::{fs, path::Path, time::Duration};
    use tokio::sync::watch;
    use uuid::Uuid;

    fn id(last: u32) -> String {
        format!("00000000-0000-0000-0000-{last:012}")
    }

    fn create_profile(data_dir: &Path) {
        crate::go_profiles::GoProfiles::new(data_dir)
            .create(
                "alpha",
                &["pi".to_owned()],
                true,
                true,
                b"synthetic-session-profile-key-000000000000",
            )
            .expect("create synthetic local Go profile");
    }

    fn copy_dir_all(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        fs::set_permissions(to, fs::metadata(from).unwrap().permissions()).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name() == "runtime" {
                continue;
            }
            let target = to.join(entry.file_name());
            let file_type = entry.file_type().unwrap();
            if file_type.is_dir() {
                copy_dir_all(&entry.path(), &target);
            } else if file_type.is_file() {
                fs::copy(entry.path(), &target).unwrap();
                fs::set_permissions(&target, entry.metadata().unwrap().permissions()).unwrap();
            }
        }
    }

    fn named_input() -> Command {
        Command {
            command_id: id(850),
            dispatch_attempt: 2,
            execution_id: id(851),
            execution_generation: 1,
            kind: Some(command::Kind::GoInput(GoInput {
                binding: Some(GoExecutionBinding {
                    account: "go-primary".into(),
                    profile_id: id(852),
                    binding_revision: id(853),
                    harness: "opencode".into(),
                    model: "opencode-go/deepseek-v4.1-flash".into(),
                    pricing: GoPricing::Paid as i32,
                }),
                input: Some(DeliverInput {
                    input_id: id(854),
                    conversation_id: id(855),
                    content: vec![ContentBlock {
                        block: Some(content_block::Block::Text(TextBlock {
                            text: "synthetic named replay".into(),
                        })),
                    }],
                    settings: Some(SettingsOverride::default()),
                    ..Default::default()
                }),
            })),
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn named_replay_is_not_admitted_or_mutated_on_old_hub() {
        let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
            capabilities: vec!["exec_v1".into()],
            ..Default::default()
        })
        .await;
        let data_dir = hub.config.data_dir.clone();
        let generation = hub.config.restore_generation;
        drop(store);
        fs::write(
            data_dir.join("hub.toml"),
            format!("restore_generation = {{ version = 3, uuid = \"{generation}\" }}\n"),
        )
        .unwrap();
        fs::write(data_dir.join(".bound-reader-floor.toml"), b"version = 3\n").unwrap();
        create_profile(&data_dir);
        let mut store = WorkerStore::open(&data_dir).unwrap();
        store.ensure_bound_reader_floor().unwrap();
        let authorization =
            NamedGoLocalOptInAuthorized::from_release_gate(ReleaseGates::tests_with_go_execution())
                .expect("test release gate authorizes floor three");
        let activation = store.activate_named_go_local_opt_in(authorization).unwrap();
        assert_eq!(activation.outcome, NamedGoLocalOptInOutcome::Activated);
        let admission = activation.admission().expect("admitted named opt-in");
        let command = named_input();
        let accepted = store
            .accept_named_command_authorized(&command, admission)
            .unwrap();
        assert!(matches!(accepted, Accept::Stored { .. }));
        let before_cj = store.cj_cursor().unwrap();
        let before_state = store.command_state(&command.command_id).unwrap().unwrap();
        let before_inbox = store.inbox_command(&command.command_id, 2).unwrap();

        let worker = Worker::new(hub.config.clone(), store)
            .with_release_gates(ReleaseGates::tests_with_go_execution());
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        tokio::time::timeout(Duration::from_secs(10), async {
            while *state.borrow_and_update() != SessionState::Live {
                state.changed().await.unwrap();
            }
        })
        .await
        .unwrap();

        let legacy_id = id(860);
        let legacy = Command {
            command_id: legacy_id.clone(),
            dispatch_attempt: 1,
            execution_id: id(861),
            execution_generation: 1,
            kind: Some(command::Kind::CancelInput(Default::default())),
        };
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(legacy)),
        })
        .await;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let support::Observed::Control(message) = hub.event().await
                    && let Some(control_up::Msg::CjRecords(batch)) = message.msg
                    && batch.records.iter().any(|record| {
                        matches!(
                            record.body.as_ref().and_then(|body| body.body.as_ref()),
                            Some(canterlot_proto::worker::v1::record_body::Body::CommandStored(fact))
                                if fact.command_id == legacy_id
                        )
                    })
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), join)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        let store = WorkerStore::open(&data_dir).unwrap();
        assert_eq!(
            store.command_state(&command.command_id).unwrap(),
            Some(before_state)
        );
        assert_eq!(
            store.inbox_command(&command.command_id, 2).unwrap(),
            before_inbox
        );
        assert!(
            store.cj_cursor().unwrap().last_seq > before_cj.last_seq,
            "the legacy command was not processed after replay"
        );
        let named_id = command.command_id.clone();
        let cursor = store.cj_cursor().unwrap();
        let records = store
            .cj_records_from(cursor.first_stored_seq, usize::MAX)
            .unwrap();
        let named_stored = records
            .iter()
            .filter_map(|record| record.body.as_ref().and_then(|body| body.body.as_ref()))
            .filter(|body| {
                matches!(
                    body,
                    canterlot_proto::worker::v1::record_body::Body::CommandStored(fact)
                        if fact.command_id == named_id
                )
            })
            .count();
        let named_bad = records.iter().any(|record| {
            match record.body.as_ref().and_then(|body| body.body.as_ref()) {
                Some(canterlot_proto::worker::v1::record_body::Body::CommandRejected(fact)) => {
                    fact.command_id == named_id
                }
                Some(canterlot_proto::worker::v1::record_body::Body::TransmissionStarted(fact)) => {
                    fact.command_id == named_id
                }
                _ => false,
            }
        });
        assert!(!named_bad, "named replay wrote a rejection or transmission");
        assert!(named_stored <= 1, "named replay duplicated its stored fact");
        assert!(
            store
                .ownership()
                .get(Uuid::parse_str(&id(851)).unwrap())
                .is_none(),
            "named replay reached execution ownership"
        );
        let cj_last_seq = store.cj_cursor().unwrap().last_seq;
        drop(store);

        let (mut new_hub, new_store) = support::ProtocolHub::start(support::Behavior {
            generation,
            committed: cj_last_seq,
            capabilities: vec!["exec_v1".into(), "go_execution_v1".into()],
            ..Default::default()
        })
        .await;
        let new_data = new_hub.config.data_dir.clone();
        drop(new_store);
        fs::remove_dir_all(&new_data).unwrap();
        copy_dir_all(&data_dir, &new_data);
        let store = WorkerStore::open(&new_data).unwrap();
        let worker = Worker::new(new_hub.config.clone(), store)
            .with_release_gates(ReleaseGates::tests_with_go_execution());
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        let live = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if *state.borrow_and_update() == SessionState::Live {
                    return true;
                }
                if state.changed().await.is_err() {
                    return false;
                }
            }
        })
        .await;
        if !matches!(live, Ok(true)) {
            let outcome = tokio::time::timeout(Duration::from_secs(3), join).await;
            match outcome {
                Ok(Ok(Ok(()))) => panic!("second worker exited cleanly before live"),
                Ok(Ok(Err(error))) => {
                    panic!("second worker failed before live: {:?}", error.kind())
                }
                Ok(Err(_)) => panic!("second worker join failed"),
                Err(_) => panic!("second worker did not settle"),
            }
        }
        let rejected_id = command.command_id.clone();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let support::Observed::Control(message) = new_hub.event().await
                    && let Some(control_up::Msg::CjRecords(batch)) = message.msg
                    && batch.records.iter().any(|record| {
                        matches!(
                            record.body.as_ref().and_then(|body| body.body.as_ref()),
                            Some(
                                canterlot_proto::worker::v1::record_body::Body::CommandRejected(
                                    fact
                                )
                            ) if fact.command_id == rejected_id
                        )
                    })
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), join)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let store = WorkerStore::open(&new_data).unwrap();
        assert!(
            store
                .command_state(&command.command_id)
                .unwrap()
                .unwrap()
                .terminal,
            "later negotiated session did not resume the pending named replay"
        );
    }

    fn changed_input(original: &Command) -> Command {
        let mut changed = original.clone();
        changed.dispatch_attempt = 3;
        let Some(command::Kind::GoInput(go)) = changed.kind.as_mut() else {
            unreachable!()
        };
        let model = {
            let binding = go.binding.as_mut().expect("binding");
            binding.model = "opencode-go/subq-savant-1.4-free".into();
            binding.pricing = GoPricing::Free as i32;
            binding.model.clone()
        };
        let input = go.input.as_mut().expect("input");
        input.settings = Some(SettingsOverride {
            model,
            ..Default::default()
        });
        changed
    }

    async fn wait_outcome(
        hub: &mut support::ProtocolHub,
    ) -> canterlot_proto::worker::v1::NamedGoCommandOutcome {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let support::Observed::Control(message) = hub.event().await
                    && let Some(control_up::Msg::NamedGoCommandOutcome(outcome)) = message.msg
                {
                    assert!(
                        canterlot_proto::limits::valid_named_go_command_outcome(&outcome),
                        "worker must send a valid typed outcome"
                    );
                    return outcome;
                }
            }
        })
        .await
        .expect("named go outcome in time")
    }

    async fn wait_live_with_connection(
        hub: &mut support::ProtocolHub,
        state: &mut watch::Receiver<crate::session::SessionState>,
    ) -> String {
        let mut control_connection = None;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if *state.borrow_and_update() == crate::session::SessionState::Live {
                    break;
                }
                tokio::select! {
                    changed = state.changed() => {
                        changed.expect("session state channel");
                    }
                    event = hub.event() => {
                        if let support::Observed::Hello(hello, _) = event
                            && hello.stream_kind == canterlot_proto::worker::v1::StreamKind::Control as i32
                        {
                            control_connection = Some(hello.connection_id);
                        }
                    }
                }
            }
        })
        .await
        .expect("worker live in time");
        while control_connection.is_none() {
            if let support::Observed::Hello(hello, _) = hub.event().await
                && hello.stream_kind == canterlot_proto::worker::v1::StreamKind::Control as i32
            {
                control_connection = Some(hello.connection_id);
            }
        }
        control_connection.expect("control connection")
    }

    #[tokio::test(flavor = "current_thread")]
    async fn named_command_outcomes_reach_hub_across_restart_compaction_and_changed_attempts() {
        let generation = Uuid::now_v7();
        let (mut hub, initial_store) = support::ProtocolHub::start(support::Behavior {
            generation,
            capabilities: vec!["exec_v1".into(), "go_execution_v1".into()],
            ..Default::default()
        })
        .await;
        let data_dir = hub.config.data_dir.clone();
        drop(initial_store);
        fs::write(
            data_dir.join("hub.toml"),
            format!("restore_generation = {{ version = 3, uuid = \"{generation}\" }}\n"),
        )
        .unwrap();
        fs::write(data_dir.join(".bound-reader-floor.toml"), b"version = 3\n").unwrap();
        create_profile(&data_dir);
        let mut store = WorkerStore::open(&data_dir).unwrap();
        store.ensure_bound_reader_floor().unwrap();
        let authorization =
            NamedGoLocalOptInAuthorized::from_release_gate(ReleaseGates::tests_with_go_execution())
                .expect("test release gate authorizes floor three");
        let activation = store.activate_named_go_local_opt_in(authorization).unwrap();
        assert_eq!(activation.outcome, NamedGoLocalOptInOutcome::Activated);
        let admission = activation.admission().expect("admitted named opt-in");
        let original = named_input();
        let accepted = store
            .accept_named_command_authorized(&original, admission)
            .unwrap();
        assert!(matches!(accepted, Accept::Stored { .. }));
        store
            .mark_terminal(&original.command_id, original.dispatch_attempt)
            .unwrap();
        let before_state = store.command_state(&original.command_id).unwrap().unwrap();
        let before_inbox = store
            .inbox_command(&original.command_id, original.dispatch_attempt)
            .unwrap();
        drop(store);

        let worker = Worker::new(hub.config.clone(), WorkerStore::open(&data_dir).unwrap())
            .with_release_gates(ReleaseGates::tests_with_go_execution());
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        let connection = wait_live_with_connection(&mut hub, &mut state).await;
        let restore = generation.to_string();

        // Изменённое назначение с известным ID — безопасный конфликт без изменения
        // прежней квитанции; повтор и меньшая попытка дают свои типы.
        let changed = changed_input(&original);
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(changed.clone())),
        })
        .await;
        let outcome = wait_outcome(&mut hub).await;
        assert_eq!(outcome.command_id, original.command_id);
        assert_eq!(outcome.dispatch_attempt, changed.dispatch_attempt);
        assert_eq!(outcome.kind, NamedGoCommandOutcomeKind::Collision as i32);
        assert_eq!(outcome.connection_id, connection);
        assert_eq!(outcome.restore_generation, restore);
        assert!(outcome.reason.is_empty());

        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(original.clone())),
        })
        .await;
        let duplicate = wait_outcome(&mut hub).await;
        assert_eq!(duplicate.kind, NamedGoCommandOutcomeKind::Duplicate as i32);
        assert_eq!(duplicate.command_id, original.command_id);

        let mut stale = original.clone();
        stale.dispatch_attempt = 1;
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(stale)),
        })
        .await;
        let stale_outcome = wait_outcome(&mut hub).await;
        assert_eq!(stale_outcome.kind, NamedGoCommandOutcomeKind::Stale as i32);
        assert_eq!(stale_outcome.command_id, original.command_id);
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), join)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        let mut store = WorkerStore::open(&data_dir).unwrap();
        assert_eq!(
            store.command_state(&original.command_id).unwrap(),
            Some(before_state.clone())
        );
        assert_eq!(
            store
                .inbox_command(&original.command_id, original.dispatch_attempt)
                .unwrap(),
            before_inbox
        );
        let cursor = store.cj_cursor().unwrap();
        let records = store
            .cj_records_from(cursor.first_stored_seq, usize::MAX)
            .unwrap();
        let stored: Vec<_> = records
            .iter()
            .filter_map(|record| record.body.as_ref().and_then(|body| body.body.as_ref()))
            .filter(|body| {
                matches!(
                    body,
                    canterlot_proto::worker::v1::record_body::Body::CommandStored(fact)
                        if fact.command_id == original.command_id
                )
            })
            .collect();
        assert!(stored.len() <= 1, "outcomes add no stored fact");
        assert!(
            !records.iter().any(|record| matches!(
                record.body.as_ref().and_then(|body| body.body.as_ref()),
                Some(canterlot_proto::worker::v1::record_body::Body::CommandRejected(fact))
                    if fact.command_id == original.command_id
            )),
            "collision/duplicate/stale must not become a rejection"
        );
        // Уплотнение CJ и переоткрытие сохраняют прежнюю личность.
        store.on_cj_ack(cursor.last_seq).unwrap();
        drop(store);
        let store = WorkerStore::open(&data_dir).unwrap();
        let worker = Worker::new(hub.config.clone(), store)
            .with_release_gates(ReleaseGates::tests_with_go_execution());
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        let new_connection = wait_live_with_connection(&mut hub, &mut state).await;
        assert_ne!(new_connection, connection, "restart uses a new connection");
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(changed)),
        })
        .await;
        let after_restart = wait_outcome(&mut hub).await;
        assert_eq!(
            after_restart.kind,
            NamedGoCommandOutcomeKind::Collision as i32
        );
        assert_eq!(after_restart.command_id, original.command_id);
        assert_eq!(after_restart.connection_id, new_connection);
        assert_eq!(after_restart.restore_generation, restore);
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), join)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let store = WorkerStore::open(&data_dir).unwrap();
        assert_eq!(
            store.command_state(&original.command_id).unwrap(),
            Some(before_state)
        );
    }
}

#[test]
fn named_go_outcome_is_validated_before_enqueue() {
    let restore = Uuid::now_v7().to_string();
    let connection = Uuid::now_v7();
    let command = Uuid::now_v7().to_string();
    assert!(
        super::named_go_outcome_message(
            crate::exec::NamedGoOutcome::Collision,
            command.clone(),
            1,
            &restore,
            connection,
        )
        .is_some()
    );
    for (outcome, command_id, attempt, restore, connection) in [
        (
            crate::exec::NamedGoOutcome::Collision,
            "not-a-uuid".to_owned(),
            1,
            restore.clone(),
            connection,
        ),
        (
            crate::exec::NamedGoOutcome::Collision,
            command.clone(),
            0,
            restore.clone(),
            connection,
        ),
        (
            crate::exec::NamedGoOutcome::Collision,
            command,
            u32::MAX,
            restore,
            connection,
        ),
        (
            crate::exec::NamedGoOutcome::Collision,
            Uuid::now_v7().to_string(),
            1,
            Uuid::now_v7().to_string(),
            Uuid::nil(),
        ),
    ] {
        assert!(
            super::named_go_outcome_message(outcome, command_id, attempt, &restore, connection,)
                .is_none()
        );
    }
    assert!(
        super::named_go_outcome_message(
            crate::exec::NamedGoOutcome::NotNamed,
            Uuid::now_v7().to_string(),
            1,
            &Uuid::now_v7().to_string(),
            connection,
        )
        .is_none()
    );
}

pub(crate) mod native_go_protocol_tests {
    use super::support;
    use crate::session::{SessionState, Worker};
    use crate::store::WorkerStore;
    use canterlot_proto::go_native_execution::{
        CAPABILITY_DATA_INCARNATION_V1, CAPABILITY_GO_NATIVE_EXECUTION_V1,
    };
    use canterlot_proto::release::ReleaseGates;
    use canterlot_proto::worker::v1::{
        Command, ControlDown, GoNativeExecutionBinding, GoNativeStart, GoPricing, Hello,
        StartExecution, StreamKind, command, control_down, control_up, record_body,
    };
    use std::fs;
    use std::time::Duration;
    use tokio::sync::watch;
    use uuid::Uuid;

    use canterlot_proto::{
        go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1 as READY,
        go_native_input_reconcile::CAPABILITY_GO_NATIVE_INPUT_RECONCILE_V1 as AUDIT,
    };

    const CAP: &str = CAPABILITY_GO_NATIVE_EXECUTION_V1;
    const ATTEMPT: u32 = 3;

    #[tokio::test]
    async fn native_control_offer_includes_ready_once_without_reconciliation() {
        let (hub, _store) = support::ProtocolHub::start(Default::default()).await;
        for release in [
            ReleaseGates::tests_with_go_native_execution(),
            ReleaseGates::tests_with_native_input_and_catalog(),
        ] {
            let caps = crate::session::advertised_capabilities_with(
                &hub.config,
                false,
                release,
                false,
                true,
            );
            for required in [CAP, CAPABILITY_DATA_INCARNATION_V1, READY] {
                assert_eq!(
                    caps.iter().filter(|cap| *cap == required).count(),
                    1,
                    "expected one {required}"
                );
            }
            assert!(!caps.iter().any(|cap| cap == AUDIT));
        }
    }

    #[tokio::test]
    async fn ready_stays_closed_without_release_or_local_admission() {
        let (hub, _store) = support::ProtocolHub::start(Default::default()).await;
        for (release, local) in [
            (ReleaseGates::tests_without_go_native_execution(), true),
            (ReleaseGates::RELEASE, false),
            (ReleaseGates::tests_with_go_execution(), true),
            (ReleaseGates::tests_with_native_input_and_catalog(), false),
        ] {
            let caps = crate::session::advertised_capabilities_with(
                &hub.config,
                false,
                release,
                true,
                local,
            );
            for forbidden in [CAP, CAPABILITY_DATA_INCARNATION_V1, READY, AUDIT] {
                assert!(!caps.iter().any(|cap| cap == forbidden));
            }
        }
    }

    fn id(slot: u8) -> String {
        format!("00000000-0000-0000-0000-{slot:012x}")
    }

    fn native_command() -> Command {
        let binding = GoNativeExecutionBinding {
            profile_name: "open-launch".into(),
            harness: "opencode".into(),
            native_profile_id: id(0x20),
            native_revision: id(0x21),
            usage_source: "reader-open".into(),
            source_profile_id: id(0x22),
            source_binding_revision: id(0x23),
            account_revision: 0x24,
            pair_generation: 0x25,
            approval_request_id: id(0x26),
            restore_generation: id(0x10),
            target_machine_id: id(0x11),
            model: "opencode-go/mock-paid".into(),
            pricing: GoPricing::Paid as i32,
        };
        Command {
            command_id: id(0x01),
            dispatch_attempt: ATTEMPT,
            execution_id: id(0x02),
            execution_generation: 4,
            kind: Some(command::Kind::GoNativeStart(GoNativeStart {
                binding: Some(binding.clone()),
                start: Some(StartExecution {
                    conversation_id: id(0x03),
                    harness: "opencode".into(),
                    native_conversation_id: id(0x12),
                    model: "opencode-go/mock-paid".into(),
                    effort: "high".into(),
                    ..Default::default()
                }),
            })),
        }
    }

    async fn wait_live(state: &mut watch::Receiver<SessionState>) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while *state.borrow_and_update() != SessionState::Live {
                state.changed().await.expect("session state channel");
            }
        })
        .await
        .expect("worker must become live");
    }

    async fn next_hello(hub: &mut support::ProtocolHub) -> canterlot_proto::worker::v1::Hello {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let support::Observed::Hello(hello, _) = hub.event().await
                    && hello.stream_kind == canterlot_proto::worker::v1::StreamKind::Control as i32
                {
                    return hello;
                }
            }
        })
        .await
        .expect("control hello event")
    }

    async fn next_data_hello(hub: &mut support::ProtocolHub) -> Hello {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let support::Observed::Hello(hello, _) = hub.event().await
                    && hello.stream_kind == StreamKind::Data as i32
                {
                    return hello;
                }
            }
        })
        .await
        .expect("data hello event")
    }

    async fn rejection(
        hub: &mut support::ProtocolHub,
        command_id: &str,
        attempt: u32,
    ) -> (bool, String) {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut stored = false;
            loop {
                if let support::Observed::Control(message) = hub.event().await
                    && let Some(control_up::Msg::CjRecords(batch)) = message.msg
                {
                    for record in batch.records {
                        match record.body.as_ref().and_then(|body| body.body.as_ref()) {
                            Some(record_body::Body::CommandStored(fact))
                                if fact.command_id == command_id =>
                            {
                                stored = true;
                            }
                            Some(record_body::Body::CommandRejected(fact))
                                if fact.command_id == command_id
                                    && fact.dispatch_attempt == attempt =>
                            {
                                return (stored, fact.reason.clone());
                            }
                            _ => {}
                        }
                    }
                }
            }
        })
        .await
        .expect("command rejection fact")
    }

    fn configure_native(config: &mut crate::config::WorkerConfig) -> tempfile::TempDir {
        use crate::config::NativeGoProfileConfig;
        use crate::machine::go_native::{read_persisted_native_identity, reconcile_profiles};
        use std::os::unix::fs::DirBuilderExt;

        let root = tempfile::tempdir().unwrap();
        let profile_root = root.path().join("prepared");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&profile_root)
            .unwrap();
        config.go_profiles.insert(
            "open-launch".into(),
            NativeGoProfileConfig {
                opencode_worker_data: false,
                opencode_home: Some(profile_root),
                pi_home: None,
                revision: id(0x21),
                usage_source: "reader-open".into(),
            },
        );
        let configured = reconcile_profiles(config);
        assert!(configured.iter().any(|entry| entry.usable));
        read_persisted_native_identity(&config.data_dir, "open-launch").unwrap();
        crate::go_profiles::GoProfiles::new(&config.data_dir)
            .create(
                "reader-open",
                &["opencode".into()],
                true,
                true,
                b"synthetic-quota-key",
            )
            .unwrap();

        root
    }

    #[tokio::test(flavor = "current_thread")]
    async fn g2_314_verified_local_profile_reaches_v4_admission() {
        verified_profile(ReleaseGates::tests_with_go_native_execution()).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn release_verified_profile_offers_native_but_rejects_wrong_restore() {
        verified_profile(ReleaseGates::RELEASE).await;
    }

    async fn verified_profile(gates: ReleaseGates) {
        let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
            generation: Uuid::parse_str(&id(0x14)).unwrap(),
            capabilities: vec![CAP.into(), CAPABILITY_DATA_INCARNATION_V1.into()],
            ..Default::default()
        })
        .await;
        let _profile = configure_native(&mut hub.config);
        let worker = Worker::new(hub.config.clone(), store).with_release_gates(gates);
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        wait_live(&mut state).await;
        let hello = next_hello(&mut hub).await;
        assert!(hello.optional_capabilities.iter().any(|cap| cap == CAP));
        assert!(hello.optional_capabilities.iter().any(|cap| cap == READY));
        assert!(!hello.optional_capabilities.iter().any(|cap| cap == AUDIT));
        assert!(hello.data_incarnation.is_none());
        let data_hello = next_data_hello(&mut hub).await;
        assert_eq!(data_hello.connection_id, hello.connection_id);
        assert!(data_hello.data_incarnation.as_deref() == Some(support::TEST_DATA_INCARNATION));
        let mut command = native_command();
        let Some(command::Kind::GoNativeStart(native)) = &mut command.kind else {
            unreachable!();
        };
        native.start.as_mut().unwrap().native_conversation_id = "ses_mock".into();
        assert!(canterlot_proto::go_native_execution::valid_command(
            &command
        ));
        let command_id = command.command_id.clone();
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(command.clone())),
        })
        .await;
        let outcome = rejection(&mut hub, &command_id, ATTEMPT).await;
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(command)),
        })
        .await;
        let collision = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let support::Observed::Control(message) = hub.event().await {
                    assert!(!matches!(
                        message.msg,
                        Some(control_up::Msg::NamedGoCommandOutcome(_))
                    ));
                    if let Some(control_up::Msg::NativeGoCommandOutcome(outcome)) = message.msg
                        && outcome.kind
                            == canterlot_proto::worker::v1::NativeGoCommandOutcomeKind::Collision
                                as i32
                    {
                        break outcome;
                    }
                }
            }
        })
        .await;
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), join)
            .await
            .expect("worker stop")
            .expect("worker task")
            .expect("worker result");
        assert_eq!(outcome, (false, "local_native_restore_mismatch".into()));
        let collision = collision.expect("typed collision for rejected receipt");
        assert_eq!(collision.command_id, command_id);
        assert_eq!(collision.dispatch_attempt, ATTEMPT);
        assert_eq!(collision.connection_id, hello.connection_id);
        assert_eq!(collision.restore_generation, hello.restore_generation);
        let floor =
            fs::read_to_string(hub.config.data_dir.join(".bound-reader-floor.toml")).unwrap();
        assert_eq!(floor.trim(), "version = 4");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn g2_314_replays_durable_native_command_after_disconnect_before_handoff() {
        let generation = Uuid::parse_str(&id(0x10)).unwrap();
        let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
            generation,
            capabilities: vec![CAP.into(), CAPABILITY_DATA_INCARNATION_V1.into()],
            ..Default::default()
        })
        .await;
        let _profile = configure_native(&mut hub.config);
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let mut worker = Worker::new(hub.config.clone(), store)
            .with_release_gates(ReleaseGates::tests_with_go_native_execution());
        worker.command_gate = Some(gate.clone());
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        wait_live(&mut state).await;
        let before = next_hello(&mut hub).await;
        assert!(before.optional_capabilities.iter().any(|cap| cap == CAP));
        let mut command = native_command();
        let Some(command::Kind::GoNativeStart(native)) = &mut command.kind else {
            unreachable!();
        };
        native.start.as_mut().unwrap().native_conversation_id = "ses_mock".into();
        assert_ne!(
            native.binding.as_ref().unwrap().target_machine_id,
            hub.config.machine_id.to_string()
        );
        assert!(canterlot_proto::go_native_execution::valid_command(
            &command
        ));
        let command_id = command.command_id.clone();
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(command.clone())),
        })
        .await;
        super::wait_command_stored(&mut hub, &command_id).await;
        hub.fail(tonic::Status::unavailable("synthetic disconnect"))
            .await;
        super::wait_backoff(&mut state).await;
        wait_live(&mut state).await;
        let after = next_hello(&mut hub).await;
        assert_ne!(before.connection_id, after.connection_id);
        assert!(after.optional_capabilities.iter().any(|cap| cap == CAP));
        // Только явная повторная выдача восстанавливает право маршрута.
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(command)),
        })
        .await;
        gate.notify_one();
        let (_, reason) = rejection(&mut hub, &command_id, ATTEMPT).await;
        stop.send_replace(true);
        join.await.unwrap().unwrap();
        assert_eq!(reason, "local_native_machine_mismatch");
    }

    #[cfg(feature = "test-seams")]
    pub(crate) mod input_audit;
    #[cfg(feature = "test-seams")]
    mod native_probe_relay;

    #[tokio::test(flavor = "current_thread")]
    async fn released_worker_without_profiles_hides_native_and_old_caps_do_not_enable_it() {
        let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
            capabilities: vec![
                "go_execution_v1".into(),
                "go_native_catalog_v1".into(),
                "compact_v1".into(),
                "steer_v1".into(),
            ],
            ..Default::default()
        })
        .await;
        let data_dir = hub.config.data_dir.clone();
        let worker = Worker::new(hub.config.clone(), store);
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        wait_live(&mut state).await;
        let hello = next_hello(&mut hub).await;
        assert!(
            !hello.optional_capabilities.iter().any(|cap| cap == CAP),
            "worker without profiles must not advertise {CAP}"
        );
        assert!(next_data_hello(&mut hub).await.data_incarnation.is_none());
        use canterlot_proto::{
            go_native_input_readiness::CAPABILITY_GO_NATIVE_INPUT_READY_V1,
            worker::v1::{DeliverInput, GoNativeInput, GoNativeInputDelivery, GoNativeInputProbe},
        };

        assert!(
            !hello
                .optional_capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_GO_NATIVE_INPUT_READY_V1)
        );
        let mut nested = native_command();
        nested.command_id = id(0x71);
        let Some(command::Kind::GoNativeStart(start)) = nested.kind.take() else {
            unreachable!();
        };
        nested.kind = Some(command::Kind::GoNativeInput(GoNativeInput {
            binding: start.binding,
            input: Some(DeliverInput::default()),
        }));
        let probe = GoNativeInputProbe {
            request_id: id(0x72),
            command_id: nested.command_id.clone(),
            dispatch_attempt: nested.dispatch_attempt,
            execution_id: nested.execution_id.clone(),
            execution_generation: nested.execution_generation,
        };
        hub.send(ControlDown {
            msg: Some(control_down::Msg::GoNativeInputProbe(probe.clone())),
        })
        .await;
        hub.send(ControlDown {
            msg: Some(control_down::Msg::GoNativeInputDelivery(
                GoNativeInputDelivery {
                    correlation: Some(probe),
                    offer_id: id(0x73),
                    command: Some(nested.clone()),
                },
            )),
        })
        .await;

        let command = native_command();
        let command_id = command.command_id.clone();
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(command)),
        })
        .await;
        let (stored, reason) = rejection(&mut hub, &command_id, ATTEMPT).await;
        assert!(!stored, "no positive inbox acknowledgement");
        assert_eq!(reason, "capability_missing");
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), join)
            .await
            .expect("worker stop")
            .expect("worker task")
            .expect("worker result");
        let store = WorkerStore::open(&data_dir).unwrap();
        assert!(
            store
                .inbox_command(&nested.command_id, ATTEMPT)
                .unwrap()
                .is_none()
        );
        for record in store.cj_records_from(1, usize::MAX).unwrap() {
            let body = record.body.and_then(|body| body.body);
            match body {
                Some(record_body::Body::CommandStored(fact)) => {
                    assert_ne!(fact.command_id, nested.command_id)
                }
                Some(record_body::Body::CommandRejected(fact)) => {
                    assert_ne!(fact.command_id, nested.command_id)
                }
                _ => {}
            }
        }
        assert!(store.inbox_command(&command_id, ATTEMPT).unwrap().is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn g2_314_unsolicited_native_echo_without_local_identity_cannot_authorize() {
        let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
            unsolicited_capability: Some(CAP.into()),
            ..Default::default()
        })
        .await;
        let data_dir = hub.config.data_dir.clone();
        let worker = Worker::new(hub.config.clone(), store)
            .with_release_gates(ReleaseGates::tests_with_go_native_execution());
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        wait_live(&mut state).await;
        let hello = next_hello(&mut hub).await;
        assert!(
            !hello.optional_capabilities.iter().any(|cap| cap == CAP),
            "a worker without local authorization must not advertise {CAP}"
        );
        let command = native_command();
        let command_id = command.command_id.clone();
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(command)),
        })
        .await;
        let (stored, reason) = rejection(&mut hub, &command_id, ATTEMPT).await;
        assert!(!stored, "no positive inbox acknowledgement");
        assert_eq!(reason, "capability_missing");
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), join)
            .await
            .expect("worker stop")
            .expect("worker task")
            .expect("worker result");
        assert!(!data_dir.join(".bound-reader-floor.toml").exists());
        let store = WorkerStore::open(&data_dir).unwrap();
        assert!(store.inbox_command(&command_id, ATTEMPT).unwrap().is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn negotiated_native_worker_still_refuses_before_inbox_and_fresh_link_requires_it() {
        let release = ReleaseGates::tests_with_go_native_execution();
        let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
            capabilities: vec![CAP.into(), CAPABILITY_DATA_INCARNATION_V1.into()],
            ..Default::default()
        })
        .await;
        let data_dir = hub.config.data_dir.clone();
        let _profile = configure_native(&mut hub.config);
        let worker = Worker::new(hub.config.clone(), store).with_release_gates(release);
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        wait_live(&mut state).await;
        let hello = next_hello(&mut hub).await;
        assert!(hello.optional_capabilities.iter().any(|cap| cap == CAP));
        let command = native_command();
        let command_id = command.command_id.clone();
        hub.send(ControlDown {
            msg: Some(control_down::Msg::Command(command)),
        })
        .await;
        let (stored, reason) = rejection(&mut hub, &command_id, ATTEMPT).await;
        assert!(!stored);
        assert_eq!(
            reason, "unsupported_command",
            "negotiation alone confers no dispatch authority"
        );
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), join)
            .await
            .expect("worker stop")
            .expect("worker task")
            .expect("worker result");
        let store = WorkerStore::open(&data_dir).unwrap();
        assert!(store.inbox_command(&command_id, ATTEMPT).unwrap().is_none());
        drop(store);

        // Тот же профиль на новом соединении без нативной возможности: прежнее
        // согласование не запоминается и не заменяется старыми возможностями Go.
        let generation = Uuid::now_v7();
        let (mut downgraded, new_store) = support::ProtocolHub::start(support::Behavior {
            generation,
            capabilities: vec![
                "go_execution_v1".into(),
                "go_native_catalog_v1".into(),
                "compact_v1".into(),
                "steer_v1".into(),
            ],
            ..Default::default()
        })
        .await;
        let _downgraded_profile = configure_native(&mut downgraded.config);
        let worker = Worker::new(downgraded.config.clone(), new_store).with_release_gates(release);
        let mut state = worker.state();
        let (stop, shutdown) = watch::channel(false);
        let join = tokio::spawn(worker.run(shutdown));
        wait_live(&mut state).await;
        let hello = next_hello(&mut downgraded).await;
        assert!(hello.optional_capabilities.iter().any(|cap| cap == CAP));
        let mut command = native_command();
        command.command_id = id(0x31);
        command.dispatch_attempt = 1;
        let command_id = command.command_id.clone();
        downgraded
            .send(ControlDown {
                msg: Some(control_down::Msg::Command(command)),
            })
            .await;
        let (stored, reason) = rejection(&mut downgraded, &command_id, 1).await;
        assert!(!stored);
        assert_eq!(reason, "capability_missing");
        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(10), join)
            .await
            .expect("worker stop")
            .expect("worker task")
            .expect("worker result");
    }
}

mod native_go_receipt_tests;

mod replay_pressure;

#[cfg(feature = "test-seams")]
#[tokio::test(flavor = "current_thread")]
async fn secret_delivery_off_thread_preserves_progress_and_revocation_order() {
    use canterlot_proto::worker::v1::{RevokeSecret, SecretDeliver, record_body::Body};
    let (mut hub, store) = support::ProtocolHub::start(support::Behavior {
        capabilities: vec!["exec_v1".into(), CAPABILITY_SECRET_REQUESTS_V2.into()],
        ..Default::default()
    })
    .await;
    let conversation = Uuid::now_v7();
    let mut worker = Worker::new(hub.config.clone(), store);
    worker.install_test_actor = Some(Box::new(move |manager| {
        manager.shared().infos.lock().unwrap().insert(
            Uuid::now_v7(),
            crate::exec::ExecInfo {
                conversation_id: conversation,
                generation: 1,
                state: "running".into(),
                outcome: String::new(),
                attached: true,
                attachment_epoch: 1,
                sj_journal_id: None,
                last_seq: 0,
                acked_seq: 0,
                retired: false,
                cj_terminal_seq: None,
                native_conversation_id: None,
                lost_journal: false,
            },
        );
    }));
    let mut state = worker.state();
    let (stop, shutdown) = watch::channel(false);
    let task = tokio::spawn(worker.run(shutdown));
    wait_live(&mut state).await;
    let (entered, started) = tokio::sync::oneshot::channel();
    let (resume, gate) = std::sync::mpsc::channel();
    let control = std::thread::current().id();
    *crate::secret::DELIVERY_PROBE.lock().unwrap() = Some(Box::new(move || {
        let background = control != std::thread::current().id();
        entered.send(background).unwrap();
        if background {
            gate.recv_timeout(Duration::from_secs(15)).unwrap();
        }
    }));
    let id = Uuid::now_v7().to_string();
    let request = SecretDeliver {
        conversation_id: conversation.to_string(),
        request_id: id.clone(),
        generation: 1,
        value: b"synthetic-delivery-probe".to_vec(),
        expires_at_ms: i64::MAX as u64,
    };
    hub.send(ControlDown {
        msg: Some(control_down::Msg::SecretDeliver(request.clone())),
    })
    .await;
    assert!(
        timeout(STATE_WAIT, started).await.unwrap().unwrap(),
        "file publication blocked Control"
    );
    hub.send(ControlDown {
        msg: Some(control_down::Msg::Command(Command {
            command_id: Uuid::now_v7().to_string(),
            dispatch_attempt: 1,
            kind: Some(command::Kind::RevokeSecret(RevokeSecret {
                conversation_id: conversation.to_string(),
                request_id: id.clone(),
                up_to: 1,
                max_expires_at_ms: request.expires_at_ms,
                reason: "revoked".into(),
            })),
            ..Default::default()
        })),
    })
    .await;
    hub.send(ControlDown {
        msg: Some(control_down::Msg::SecretDeliver(request)),
    })
    .await;
    timeout(STATE_WAIT, async {
        let mut beats = 0;
        while beats < 3 {
            if let support::Observed::Control(message) = hub.event().await
                && matches!(message.msg, Some(control_up::Msg::Heartbeat(_)))
            {
                beats += 1;
            }
        }
        resume.send(()).unwrap();
        let mut facts = Vec::new();
        let mut file = None;
        while facts.len() < 3 {
            if let support::Observed::Control(message) = hub.event().await
                && let Some(control_up::Msg::CjRecords(batch)) = message.msg
            {
                for record in batch.records {
                    match record.body.and_then(|body| body.body) {
                        Some(Body::SecretDelivered(f)) if f.request_id == id => {
                            facts.push("delivered");
                            file = Some(PathBuf::from(f.path));
                        }
                        Some(Body::SecretRemoved(f)) if f.request_id == id => facts.push("removed"),
                        Some(Body::SecretFailed(f)) if f.request_id == id => facts.push("failed"),
                        _ => {}
                    }
                }
            }
        }
        assert_eq!(facts, ["delivered", "removed", "failed"]);
        assert!(!file.unwrap().exists());
    })
    .await
    .unwrap();
    stop.send_replace(true);
    task.await.unwrap().unwrap();
}
