//! Сквозной транспорт прямого опроса Go через настоящий управляющий поток:
//! объявление возможности, выдача из сохранённой потребности, ответы мимо
//! заменяемого `LimitsReport`, параллельные пары, отключение и переподключение.

use std::time::Duration;

use canterlot_hub::{
    config::{HubTimers, LimitsConfig},
    go_usage::{
        GoUsageSchedulerConfig, MAX_GO_USAGE_POLL_RESERVATIONS, PollSource, request_poll_in_tx,
        set_poll_source_in_tx,
    },
    grpc::PROTOCOL_VERSION,
    machines::{self, NewMachine},
    session::{CAPABILITY_GO_LEGACY_SUPPRESSION_V1, CAPABILITY_GO_USAGE_POLL_V1},
    testkit::{self, TestHub, TestHubOptions},
};
use canterlot_proto::{
    limits::MAX_MESSAGE_BYTES,
    worker::v1::{
        ControlDown, ControlUp, GoLegacyAccount, GoUsagePoll, GoUsagePollResult,
        GoUsagePollSuccess, GoUsagePollWindow, GoUsageWindowStatus, HarnessInfo, Heartbeat, Hello,
        HelloReply, LimitDataConfidence, LimitObservation, LimitWindow, LimitsReport,
        MachineReport, ModelInfo, StreamKind, control_down, control_up, hello_reply,
        worker_control_client::WorkerControlClient,
    },
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use sqlx::PgPool;
use tokio::{sync::mpsc, time::timeout};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request, Streaming,
    transport::{Certificate, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(15);
const PROFILE: Uuid = Uuid::from_u128(0x4481_0000_0000_7000_8000_0000_0000_0201);
const REVISION: Uuid = Uuid::from_u128(0x4481_0000_0000_7000_8000_0000_0000_0202);

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn config() -> GoUsageSchedulerConfig {
    GoUsageSchedulerConfig {
        tick: Duration::from_millis(20),
        periodic_target: Duration::from_secs(240),
        reply_timeout: Duration::from_secs(5),
        candidate_limit: 16,
        startup_invalidate: true,
        failure_jitter: Duration::ZERO,
    }
}

fn short_limits() -> LimitsConfig {
    let floor = Duration::from_millis(50);
    let mut limits = LimitsConfig {
        poll_min_interval: floor,
        ..LimitsConfig::default()
    };
    limits.poll_floor.insert("opencode".into(), floor);
    limits
}

async fn wait_until<F, Fut>(label: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    timeout(WAIT, async {
        loop {
            if condition().await {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("condition not reached: {label}"));
}

async fn wait_backend_blocked(pool: &PgPool, holder_pid: i32) {
    wait_until("blocked backend appears", || {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "select count(*) from pg_stat_activity
                  where datname=current_database() and $1=any(pg_blocking_pids(pid))",
            )
            .bind(holder_pid)
            .fetch_one(&pool)
            .await
            .unwrap_or(0)
                >= 1
        }
    })
    .await;
}

async fn designate(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
    machine: Uuid,
    now: DateTime<Utc>,
) -> TestResult {
    let mut tx = canterlot_hub::db::begin(pool).await?;
    set_poll_source_in_tx(
        &mut tx,
        owner,
        account,
        PollSource {
            machine_id: machine,
            profile_id: PROFILE,
            binding_revision: REVISION,
        },
        now,
    )
    .await?;
    tx.commit().await?;
    let mut tx = canterlot_hub::db::begin(pool).await?;
    request_poll_in_tx(&mut tx, owner, account, now).await?;
    tx.commit().await?;
    Ok(())
}

struct Worker {
    tx: mpsc::Sender<ControlUp>,
    stream: Streaming<ControlDown>,
}

impl Worker {
    async fn next(&mut self) -> control_down::Msg {
        timeout(WAIT, self.stream.message())
            .await
            .expect("hub message in time")
            .expect("stream transport")
            .expect("stream open")
            .msg
            .expect("control message")
    }

    async fn poll(&mut self) -> GoUsagePoll {
        loop {
            if let control_down::Msg::GoUsagePoll(poll) = self.next().await {
                return poll;
            }
        }
    }

    async fn send(&self, msg: control_up::Msg) {
        self.tx
            .send(ControlUp { msg: Some(msg) })
            .await
            .expect("control stream send");
    }
}

async fn next_legacy_status(worker: &mut Worker) -> (String, bool) {
    loop {
        if let control_down::Msg::GoLegacySuppression(status) = worker.next().await {
            assert!(
                canterlot_proto::limits::valid_go_legacy_suppression(&status),
                "hub status must name exactly one valid local account"
            );
            return (status.account, status.suppressed);
        }
    }
}

async fn announce_legacy_account(worker: &Worker, account: &str) {
    worker
        .send(control_up::Msg::GoLegacyAccount(GoLegacyAccount {
            account: account.into(),
            ..Default::default()
        }))
        .await;
}

async fn insert_named_lifecycle(
    pool: &PgPool,
    owner: Uuid,
    account: &str,
    machine: Uuid,
) -> TestResult2 {
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, origin, converted_at, confirmation_id,
            polling_machine_id, updated_at)
         values($1, 'opencode', $2, 'named', 'fresh', now(), $3, $4, now())",
    )
    .bind(owner)
    .bind(account)
    .bind(Uuid::now_v7())
    .bind(machine)
    .execute(pool)
    .await?;
    Ok(())
}

type TestResult2 = Result<(), sqlx::Error>;

async fn wait_connection_gone(registry: &canterlot_hub::session::Registry, machine: Uuid) {
    wait_until("control connection removed", || {
        let registry = registry.clone();
        async move { registry.connection_id(machine).is_none() }
    })
    .await;
}

async fn connect(
    hub: &TestHub,
    machine: &NewMachine,
    connection: Uuid,
    journal_id: Uuid,
    capabilities: &[&str],
) -> (Worker, Vec<String>) {
    let (worker, reply) = open_control(hub, machine, connection, journal_id, capabilities).await;
    match reply.result {
        Some(hello_reply::Result::Accepted(accepted)) => (worker, accepted.capabilities),
        other => panic!("expected accepted hello, got {other:?}"),
    }
}

async fn open_control(
    hub: &TestHub,
    machine: &NewMachine,
    connection: Uuid,
    journal_id: Uuid,
    capabilities: &[&str],
) -> (Worker, HelloReply) {
    let mut worker = begin_control(hub, machine, connection, journal_id, capabilities).await;
    let reply = match worker.next().await {
        control_down::Msg::HelloReply(reply) => reply,
        other => panic!("expected hello reply, got {other:?}"),
    };
    (worker, reply)
}

async fn begin_control(
    hub: &TestHub,
    machine: &NewMachine,
    connection: Uuid,
    journal_id: Uuid,
    capabilities: &[&str],
) -> Worker {
    let (tx, rx) = mpsc::channel(16);
    let hello = Hello {
        installation_id: hub.installation.installation_id.to_string(),
        machine_id: machine.machine_id.to_string(),
        restore_generation: hub.installation.restore_generation.to_string(),
        protocol_version: PROTOCOL_VERSION,
        connection_id: connection.to_string(),
        cj_journal_id: journal_id.to_string(),
        boot_id: Uuid::now_v7().to_string(),
        stream_kind: StreamKind::Control as i32,
        optional_capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
        ..Hello::default()
    };
    tx.send(ControlUp {
        msg: Some(control_up::Msg::Hello(hello)),
    })
    .await
    .expect("hello send");
    let endpoint = Endpoint::from_shared(format!("https://{}", hub.addr))
        .unwrap()
        .tls_config(
            ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(&hub.pki.ca_pem))
                .domain_name("localhost"),
        )
        .unwrap()
        .connect_timeout(WAIT)
        .connect()
        .await
        .unwrap();
    let mut client = WorkerControlClient::new(endpoint)
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .max_encoding_message_size(MAX_MESSAGE_BYTES);
    let mut request = Request::new(ReceiverStream::new(rx));
    let mut credential = format!("Bearer {}", machine.token)
        .parse::<tonic::metadata::MetadataValue<_>>()
        .unwrap();
    credential.set_sensitive(true);
    request.metadata_mut().insert("authorization", credential);
    let stream = client.control(request).await.unwrap().into_inner();
    Worker { tx, stream }
}

fn window(status: GoUsageWindowStatus, percent: u32, reset: DateTime<Utc>) -> GoUsagePollWindow {
    GoUsagePollWindow {
        status: status as i32,
        percent: Some(percent),
        resets_at_seconds: u64::try_from(reset.timestamp()).unwrap(),
        resets_at_nanos: reset.timestamp_subsec_nanos(),
    }
}

fn success(poll: &GoUsagePoll, fetched_at: DateTime<Utc>) -> GoUsagePollResult {
    GoUsagePollResult {
        account: poll.account.clone(),
        profile_id: poll.profile_id.clone(),
        binding_revision: poll.binding_revision.clone(),
        attempt: poll.attempt,
        restore_generation: poll.restore_generation.clone(),
        connection_id: poll.connection_id.clone(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: u64::try_from(fetched_at.timestamp_millis()).unwrap(),
            rolling: Some(window(
                GoUsageWindowStatus::Ok,
                20,
                fetched_at + ChronoDuration::hours(4),
            )),
            weekly: Some(window(
                GoUsageWindowStatus::Ok,
                30,
                fetched_at + ChronoDuration::days(6),
            )),
            monthly: Some(window(
                GoUsageWindowStatus::Ok,
                40,
                fetched_at + ChronoDuration::days(30),
            )),
        }),
        failure: None,
    }
}

async fn snapshot_count(pool: &PgPool, account: &str) -> i64 {
    sqlx::query_scalar("select count(*) from go_usage_snapshots where account=$1")
        .bind(account)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn outstanding(pool: &PgPool, account: &str) -> Option<i64> {
    sqlx::query_scalar("select outstanding_attempt from go_usage_poll_state where account=$1")
        .bind(account)
        .fetch_optional(pool)
        .await
        .unwrap()
        .flatten()
}

#[tokio::test]
async fn real_control_stream_publishes_parallel_pairs_and_keeps_legacy_limits_report() -> TestResult
{
    let pool = testkit::db().await;
    let cfg = config();
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                handshake: Duration::from_secs(5),
                dispatch_sweep: Duration::from_secs(60),
                ..HubTimers::default()
            },
            limits: short_limits(),
            go_usage_poll: Some(cfg),
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let machine = machines::add(&pool, owner, "synthetic-go-worker").await?;
    testkit::offer_provider(&pool, machine.machine_id, "claude").await;

    // Старый воркер без возможности не согласовывает её и не получает адресный опрос.
    let journal = Uuid::now_v7();
    let connection_old = Uuid::now_v7();
    let (mut old, old_caps) = connect(&hub, &machine, connection_old, journal, &["pilot_v1"]).await;
    assert!(
        !old_caps
            .iter()
            .any(|cap| cap == CAPABILITY_GO_USAGE_POLL_V1)
    );
    designate(&pool, owner, "account-a", machine.machine_id, Utc::now()).await?;
    designate(&pool, owner, "account-b", machine.machine_id, Utc::now()).await?;
    assert!(
        timeout(Duration::from_millis(250), old.stream.message())
            .await
            .is_err(),
        "old worker without capability must not receive go poll"
    );
    drop(old);
    let registry = hub.registry.clone();
    let machine_id = machine.machine_id;
    wait_until("old control connection removed", || {
        let registry = registry.clone();
        async move { registry.connection_id(machine_id).is_none() }
    })
    .await;

    let connection = Uuid::now_v7();
    let (mut worker, caps) = connect(
        &hub,
        &machine,
        connection,
        journal,
        &["pilot_v1", CAPABILITY_GO_USAGE_POLL_V1],
    )
    .await;
    assert!(caps.iter().any(|cap| cap == CAPABILITY_GO_USAGE_POLL_V1));
    let mut pair_a = None;
    let mut pair_b = None;
    while pair_a.is_none() || pair_b.is_none() {
        let poll = worker.poll().await;
        match poll.account.as_str() {
            "account-a" => pair_a = Some(poll),
            "account-b" => pair_b = Some(poll),
            other => panic!("unexpected account {other}"),
        }
    }
    let pair_a = pair_a.unwrap();
    let pair_b = pair_b.unwrap();
    assert_eq!(pair_a.attempt, 1);
    assert_eq!(pair_b.attempt, 1);

    // Снимок текущего Control подтверждает адрес обычного отчёта до блокировки пары A.
    worker
        .send(control_up::Msg::MachineReport(MachineReport {
            worker_version: "test".into(),
            allowed_roots: vec!["/tmp".into()],
            harnesses: vec![HarnessInfo {
                harness: "claude".into(),
                provider: "claude".into(),
                account: "owner".into(),
                title: "Synthetic Claude".into(),
                models: vec![ModelInfo {
                    id: "synthetic".into(),
                    title: "Synthetic model".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }))
        .await;
    let control_down::Msg::LimitsSnapshot(initial) = worker.next().await else {
        panic!("initial Claude snapshot");
    };
    assert_eq!(initial.provider, "claude");
    assert_eq!(initial.account, "owner");
    assert!(initial.current.is_empty());

    // Медленная блокировка пары A не мешает отчёту обычных лимитов, heartbeat и паре B.
    let mut blocker = canterlot_hub::db::begin(&pool).await?;
    sqlx::query(
        "select provider from provider_limits where provider='opencode' and account=$1 for update",
    )
    .bind("account-a")
    .fetch_one(&mut *blocker)
    .await?;
    let now = Utc::now();
    worker
        .send(control_up::Msg::GoUsagePollResult(success(&pair_a, now)))
        .await;
    worker
        .send(control_up::Msg::Heartbeat(Heartbeat {
            seq: 7,
            machine_time_ms: now.timestamp_millis() as u64,
        }))
        .await;
    let ack = timeout(Duration::from_secs(5), async {
        loop {
            if let control_down::Msg::HeartbeatAck(ack) = worker.next().await {
                break ack;
            }
        }
    })
    .await
    .expect("heartbeat remains responsive");
    assert_eq!(ack.seq, 7);
    let observed = now.timestamp_millis() as u64;
    worker
        .send(control_up::Msg::LimitsReport(LimitsReport {
            observations: vec![LimitObservation {
                provider: "claude".into(),
                window: LimitWindow::Weekly as i32,
                used_permille: 250,
                resets_at_ms: (now + ChronoDuration::hours(2)).timestamp_millis() as u64,
                observed_machine_ms: observed,
                data_confidence: LimitDataConfidence::Exact as i32,
                account: "owner".into(),
            }],
            ..Default::default()
        }))
        .await;
    let pool_report = pool.clone();
    wait_until("ordinary limits report applied", || {
        let pool = pool_report.clone();
        async move {
            sqlx::query_scalar::<_, i64>(
                "select count(*) from limit_snapshots where provider='claude' and machine_id=$1",
            )
            .bind(machine.machine_id)
            .fetch_one(&pool)
            .await
            .unwrap_or(0)
                > 0
        }
    })
    .await;
    // Пока A заперта, ответ B всё равно публикуется отдельной транзакцией.
    worker
        .send(control_up::Msg::GoUsagePollResult(success(&pair_b, now)))
        .await;
    let pool_b = pool.clone();
    wait_until("pair B snapshot", || {
        let pool = pool_b.clone();
        async move { snapshot_count(&pool, "account-b").await > 0 }
    })
    .await;
    assert_eq!(snapshot_count(&pool, "account-a").await, 0);
    blocker.commit().await?;
    let pool_a = pool.clone();
    wait_until("pair A snapshot", || {
        let pool = pool_a.clone();
        async move { snapshot_count(&pool, "account-a").await > 0 }
    })
    .await;
    drop(worker);
    assert_eq!(MAX_GO_USAGE_POLL_RESERVATIONS, 4);
    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}

#[tokio::test]
async fn real_control_stream_disconnects_reconnect_late_reply_and_expiry() -> TestResult {
    let pool = testkit::db().await;
    let mut cfg = config();
    cfg.reply_timeout = Duration::from_secs(1);
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                handshake: Duration::from_secs(5),
                dispatch_sweep: Duration::from_secs(60),
                ..HubTimers::default()
            },
            limits: short_limits(),
            go_usage_poll: Some(cfg),
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let machine = machines::add(&pool, owner, "synthetic-reconnect").await?;
    designate(&pool, owner, "account-a", machine.machine_id, Utc::now()).await?;

    let journal = Uuid::now_v7();
    let first_connection = Uuid::now_v7();
    let (worker_one, caps) = connect(
        &hub,
        &machine,
        first_connection,
        journal,
        &[CAPABILITY_GO_USAGE_POLL_V1],
    )
    .await;
    assert!(caps.iter().any(|cap| cap == CAPABILITY_GO_USAGE_POLL_V1));
    let mut worker_one = worker_one;
    let first = worker_one.poll().await;
    assert_eq!(first.attempt, 1);
    assert_eq!(first.connection_id, first_connection.to_string());
    drop(worker_one);
    let pool_disconnect = pool.clone();
    wait_until("disconnect invalidates attempt", || {
        let pool = pool_disconnect.clone();
        async move { outstanding(&pool, "account-a").await.is_none() }
    })
    .await;

    let second_connection = Uuid::now_v7();
    let (mut worker_two, _) = connect(
        &hub,
        &machine,
        second_connection,
        journal,
        &[CAPABILITY_GO_USAGE_POLL_V1],
    )
    .await;
    let second = worker_two.poll().await;
    assert_eq!(second.attempt, 2);
    assert_eq!(second.connection_id, second_connection.to_string());

    // Запоздалый ответ старой попытки на новом соединении отбрасывается без публикации.
    let now = Utc::now();
    worker_two
        .send(control_up::Msg::GoUsagePollResult(success(&first, now)))
        .await;
    let pool_stale = pool.clone();
    wait_until("late old reply ignored", || {
        let pool = pool_stale.clone();
        async move {
            let stored = outstanding(&pool, "account-a").await;
            stored == Some(2)
        }
    })
    .await;
    assert_eq!(snapshot_count(&pool, "account-a").await, 0);
    worker_two
        .send(control_up::Msg::GoUsagePollResult(success(&second, now)))
        .await;
    let pool_pub = pool.clone();
    wait_until("second attempt published", || {
        let pool = pool_pub.clone();
        async move { snapshot_count(&pool, "account-a").await == 1 }
    })
    .await;

    // Явное истечение срока активной попытки сохраняет последний успех.
    designate(&pool, owner, "account-b", machine.machine_id, Utc::now()).await?;
    let poll_b = loop {
        let poll = worker_two.poll().await;
        if poll.account == "account-b" {
            break poll;
        }
    };
    assert_eq!(poll_b.attempt, 1);
    let pool_expiry = pool.clone();
    wait_until("expiry records reply_timeout", || {
        let pool = pool_expiry.clone();
        async move {
            let code: Option<String> = sqlx::query_scalar(
                "select last_failure_code from go_usage_poll_state where account='account-b'",
            )
            .fetch_one(&pool)
            .await
            .unwrap_or(None);
            code.is_some_and(|code| code == "reply_timeout")
        }
    })
    .await;
    assert!(outstanding(&pool, "account-b").await.is_none());

    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}

#[tokio::test]
async fn real_stream_disconnect_cancels_blocked_reply_without_publishing() -> TestResult {
    let pool = testkit::db().await;
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                handshake: Duration::from_secs(5),
                dispatch_sweep: Duration::from_secs(60),
                ..HubTimers::default()
            },
            limits: short_limits(),
            go_usage_poll: Some(config()),
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let machine = machines::add(&pool, owner, "synthetic-cancel").await?;
    designate(&pool, owner, "account-a", machine.machine_id, Utc::now()).await?;
    let journal = Uuid::now_v7();
    let first_connection = Uuid::now_v7();
    let (mut worker, _) = connect(
        &hub,
        &machine,
        first_connection,
        journal,
        &[CAPABILITY_GO_USAGE_POLL_V1],
    )
    .await;
    let first = worker.poll().await;
    let mut blocker = canterlot_hub::db::begin(&pool).await?;
    sqlx::query(
        "select provider from provider_limits where provider='opencode' and account=$1 for update",
    )
    .bind("account-a")
    .fetch_one(&mut *blocker)
    .await?;
    let holder_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
        .fetch_one(&mut *blocker)
        .await?;
    worker
        .send(control_up::Msg::GoUsagePollResult(success(
            &first,
            Utc::now(),
        )))
        .await;
    wait_backend_blocked(&pool, holder_pid).await;
    drop(worker);
    let registry = hub.registry.clone();
    let machine_id = machine.machine_id;
    wait_until("disconnected control removed", || {
        let registry = registry.clone();
        async move { registry.connection_id(machine_id).is_none() }
    })
    .await;
    blocker.rollback().await?;
    let pool_state = pool.clone();
    wait_until("disconnect invalidates attempt after pair unlocks", || {
        let pool = pool_state.clone();
        async move { outstanding(&pool, "account-a").await.is_none() }
    })
    .await;
    assert_eq!(snapshot_count(&pool, "account-a").await, 0);
    let second_connection = Uuid::now_v7();
    let (mut worker_two, _) = connect(
        &hub,
        &machine,
        second_connection,
        journal,
        &[CAPABILITY_GO_USAGE_POLL_V1],
    )
    .await;
    let second = worker_two.poll().await;
    assert_eq!(second.attempt, 2);
    worker_two
        .send(control_up::Msg::GoUsagePollResult(success(
            &second,
            Utc::now(),
        )))
        .await;
    let pool_pub = pool.clone();
    wait_until("fresh attempt after cancellation publishes", || {
        let pool = pool_pub.clone();
        async move { snapshot_count(&pool, "account-a").await == 1 }
    })
    .await;
    drop(worker_two);
    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}

#[tokio::test]
async fn real_control_stream_negotiates_legacy_suppression_and_reconciles_status() -> TestResult {
    let pool = testkit::db().await;
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                handshake: Duration::from_secs(5),
                dispatch_sweep: Duration::from_millis(25),
                ..HubTimers::default()
            },
            limits: short_limits(),
            go_usage_poll: Some(config()),
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let machine = machines::add(&pool, owner, "synthetic-legacy-sync").await?;
    testkit::offer_provider(&pool, machine.machine_id, "opencode").await;
    let journal = Uuid::now_v7();

    // Более 32 подтверждённых чужих пар владельца не мешают адресному статусу A.
    for index in 0..40 {
        insert_named_lifecycle(
            &pool,
            owner,
            &format!("other-{index:02}"),
            machine.machine_id,
        )
        .await?;
    }
    sqlx::query(
        "insert into quota_pair_lifecycle
           (owner_id, provider, account, mode, origin, updated_at)
         values($1, 'opencode', 'account-b', 'legacy', 'converted', now())",
    )
    .bind(owner)
    .execute(&pool)
    .await?;

    let old_connection = Uuid::now_v7();
    let (old, old_caps) = connect(&hub, &machine, old_connection, journal, &["pilot_v1"]).await;
    assert!(
        !old_caps
            .iter()
            .any(|cap| cap == CAPABILITY_GO_LEGACY_SUPPRESSION_V1)
    );
    assert!(
        !old_caps
            .iter()
            .any(|cap| cap == CAPABILITY_GO_USAGE_POLL_V1)
    );
    drop(old);
    wait_connection_gone(&hub.registry, machine.machine_id).await;

    let connection = Uuid::now_v7();
    let (mut worker, caps) = connect(
        &hub,
        &machine,
        connection,
        journal,
        &[
            "pilot_v1",
            CAPABILITY_GO_USAGE_POLL_V1,
            CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
        ],
    )
    .await;
    assert!(
        caps.iter()
            .any(|cap| cap == CAPABILITY_GO_LEGACY_SUPPRESSION_V1)
    );
    assert!(caps.iter().any(|cap| cap == CAPABILITY_GO_USAGE_POLL_V1));
    // Разрешение старого опроса требует отчёта о том же адресе на этом соединении.
    worker
        .send(control_up::Msg::MachineReport(MachineReport {
            worker_version: "1.78.1".into(),
            harnesses: vec![HarnessInfo {
                harness: "opencode".into(),
                provider: "opencode".into(),
                title: "OpenCode".into(),
                account: "account-a".into(),
                models: vec![ModelInfo {
                    id: "opencode-go/deepseek-v4.1-flash".into(),
                    title: "Synthetic model".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }))
        .await;
    wait_until("current report confirms account-a", || async {
        sqlx::query_scalar(
            "select exists(select 1 from machine_harnesses
             where machine_id=$1 and provider='opencode' and account='account-a')",
        )
        .bind(machine.machine_id)
        .fetch_one(&pool)
        .await
        .expect("read reported legacy scope")
    })
    .await;
    announce_legacy_account(&worker, "account-a").await;
    assert_eq!(
        next_legacy_status(&mut worker).await,
        ("account-a".to_owned(), false),
        "40 unrelated named pairs and a legacy row must still return an exact allowing status for A"
    );

    insert_named_lifecycle(&pool, owner, "account-a", machine.machine_id).await?;
    assert_eq!(
        next_legacy_status(&mut worker).await,
        ("account-a".to_owned(), true),
        "periodic reconciliation must deliver the committed named status for A"
    );

    // Повторный объявленный аккаунт не меняет адресацию и не открывает пару.
    announce_legacy_account(&worker, "account-a").await;
    drop(worker);
    wait_connection_gone(&hub.registry, machine.machine_id).await;
    let reconnected = Uuid::now_v7();
    let (mut worker, _) = connect(
        &hub,
        &machine,
        reconnected,
        journal,
        &[
            "pilot_v1",
            CAPABILITY_GO_USAGE_POLL_V1,
            CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
        ],
    )
    .await;
    announce_legacy_account(&worker, "account-a").await;
    assert_eq!(
        next_legacy_status(&mut worker).await,
        ("account-a".to_owned(), true),
        "reconnect gets the current authoritative status for the announced local account"
    );

    // Старый воркер без возможности не получает новый тип сообщения.
    drop(worker);
    wait_connection_gone(&hub.registry, machine.machine_id).await;
    let old_connection = Uuid::now_v7();
    let (mut worker_old, caps) = connect(
        &hub,
        &machine,
        old_connection,
        journal,
        &["pilot_v1", CAPABILITY_GO_USAGE_POLL_V1],
    )
    .await;
    assert!(caps.iter().any(|cap| cap == CAPABILITY_GO_USAGE_POLL_V1));
    assert!(
        !caps
            .iter()
            .any(|cap| cap == CAPABILITY_GO_LEGACY_SUPPRESSION_V1)
    );
    insert_named_lifecycle(&pool, owner, "account-c", machine.machine_id).await?;
    assert!(
        timeout(Duration::from_millis(200), worker_old.stream.message())
            .await
            .is_err(),
        "worker without suppression capability must not receive the new message"
    );
    drop(worker_old);
    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}

#[tokio::test]
async fn named_poll_requires_drain_on_another_machine() -> TestResult {
    let pool = testkit::db().await;
    let limits = short_limits();
    let mut scheduler_config = config();
    scheduler_config.tick = Duration::from_secs(3600);
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                dispatch_sweep: Duration::from_millis(25),
                ..HubTimers::default()
            },
            limits: limits.clone(),
            go_usage_poll: Some(scheduler_config.clone()),
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let legacy = machines::add(&pool, owner, "synthetic-legacy-worker").await?;
    let poller = machines::add(&pool, owner, "synthetic-direct-worker").await?;
    let (mut legacy_worker, _) = connect(
        &hub,
        &legacy,
        Uuid::now_v7(),
        Uuid::now_v7(),
        &["pilot_v1", CAPABILITY_GO_LEGACY_SUPPRESSION_V1],
    )
    .await;
    legacy_worker
        .send(control_up::Msg::MachineReport(MachineReport {
            harnesses: vec![HarnessInfo {
                harness: "opencode".into(),
                provider: "opencode".into(),
                title: "Synthetic OpenCode".into(),
                account: "owner".into(),
                ..Default::default()
            }],
            ..Default::default()
        }))
        .await;
    announce_legacy_account(&legacy_worker, "owner").await;
    assert_eq!(
        next_legacy_status(&mut legacy_worker).await,
        ("owner".into(), false)
    );

    let (mut direct_worker, _) = connect(
        &hub,
        &poller,
        Uuid::now_v7(),
        Uuid::now_v7(),
        &[
            "pilot_v1",
            CAPABILITY_GO_USAGE_POLL_V1,
            CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
        ],
    )
    .await;
    insert_named_lifecycle(&pool, owner, "owner", poller.machine_id).await?;
    assert_eq!(
        next_legacy_status(&mut legacy_worker).await,
        ("owner".into(), true)
    );

    let scheduler = canterlot_hub::go_usage::GoUsageScheduler::new(
        pool.clone(),
        hub.registry.clone(),
        std::sync::Arc::new(limits),
        hub.installation.restore_generation,
        scheduler_config,
    );
    let now = Utc::now();
    designate(&pool, owner, "owner", poller.machine_id, now).await?;
    designate(&pool, owner, "sibling", poller.machine_id, now).await?;
    scheduler.run_once(now + ChronoDuration::seconds(1)).await?;
    assert_eq!(
        outstanding(&pool, "owner").await,
        None,
        "a v1 status cannot prove remote drain"
    );
    assert_eq!(direct_worker.poll().await.account, "sibling");

    drop(legacy_worker);
    wait_connection_gone(&hub.registry, legacy.machine_id).await;
    scheduler.run_once(now + ChronoDuration::seconds(2)).await?;
    assert_eq!(
        outstanding(&pool, "owner").await,
        None,
        "disconnect cannot prove remote drain"
    );

    drop(direct_worker);
    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}

#[tokio::test]
async fn named_poll_blocks_on_unreported_old_worker() -> TestResult {
    let pool = testkit::db().await;
    let limits = LimitsConfig::default();
    let mut scheduler_config = config();
    scheduler_config.tick = Duration::from_secs(3600);
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            limits: limits.clone(),
            go_usage_poll: Some(scheduler_config.clone()),
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let legacy = machines::add(&pool, owner, "synthetic-unreported-worker").await?;
    let poller = machines::add(&pool, owner, "synthetic-named-worker").await?;
    let (old, caps) = connect(&hub, &legacy, Uuid::now_v7(), Uuid::now_v7(), &["pilot_v1"]).await;
    assert!(
        !caps
            .iter()
            .any(|cap| cap == CAPABILITY_GO_LEGACY_SUPPRESSION_V1)
    );
    let (mut direct, _) = connect(
        &hub,
        &poller,
        Uuid::now_v7(),
        Uuid::now_v7(),
        &[
            "pilot_v1",
            CAPABILITY_GO_USAGE_POLL_V1,
            CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
        ],
    )
    .await;
    let scheduler = canterlot_hub::go_usage::GoUsageScheduler::new(
        pool.clone(),
        hub.registry.clone(),
        std::sync::Arc::new(limits),
        hub.installation.restore_generation,
        scheduler_config,
    );
    let now = Utc::now();
    designate(&pool, owner, "trial", poller.machine_id, now).await?;
    scheduler.run_once(now).await?;
    assert_eq!(direct.poll().await.account, "trial");

    insert_named_lifecycle(&pool, owner, "unreported-go-account", poller.machine_id).await?;
    designate(
        &pool,
        owner,
        "unreported-go-account",
        poller.machine_id,
        now,
    )
    .await?;
    scheduler.run_once(now).await?;
    assert_eq!(outstanding(&pool, "unreported-go-account").await, None);
    drop(old);
    wait_connection_gone(&hub.registry, legacy.machine_id).await;
    scheduler.run_once(now).await?;
    assert_eq!(outstanding(&pool, "unreported-go-account").await, None);

    drop(direct);
    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}

#[cfg(feature = "fault-injection")]
async fn stale_hello_publication_case(old_has_ack: bool) -> TestResult {
    use canterlot_hub::fault_injection::Point;
    use canterlot_proto::limits::CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1;

    let pool = testkit::db().await;
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            go_usage_poll: Some(config()),
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let machine = machines::add(&pool, owner, "synthetic-reused-hello").await?;
    let sibling = machines::add(&pool, owner, "synthetic-independent-worker").await?;
    let connection = Uuid::now_v7();
    let journal = Uuid::now_v7();
    let legacy = ["pilot_v1", CAPABILITY_GO_LEGACY_SUPPRESSION_V1];
    let ack = [
        "pilot_v1",
        "exec_v1",
        CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
        CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1,
    ];
    let (old_caps, current_caps) = if old_has_ack {
        (ack.as_slice(), legacy.as_slice())
    } else {
        (legacy.as_slice(), ack.as_slice())
    };
    let (other, other_caps) = connect(&hub, &sibling, Uuid::now_v7(), Uuid::now_v7(), &ack).await;
    let paused = hub
        .faults
        .pause_next(Point::BeforeControlAcceptedPublication);
    let mut old = begin_control(&hub, &machine, connection, journal, old_caps).await;
    let release = timeout(WAIT, paused)
        .await
        .expect("old accepted publication is paused")?;
    hub.registry.expire_control_for_tests(machine.machine_id);
    let (current, accepted) = connect(&hub, &machine, connection, journal, current_caps).await;
    assert_eq!(hub.registry.capabilities(machine.machine_id), accepted);
    assert_eq!(hub.registry.is_reconciled(machine.machine_id), old_has_ack);

    release.send(()).expect("old publication is still paused");
    let old_reply = timeout(WAIT, old.stream.message())
        .await
        .expect("old publication ended");
    let replacement = (
        hub.registry.capabilities(machine.machine_id),
        hub.registry.is_reconciled(machine.machine_id),
    );
    assert_eq!(
        replacement,
        (accepted, old_has_ack),
        "stale acceptance changed the replacement"
    );
    assert_eq!(hub.registry.capabilities(sibling.machine_id), other_caps);
    assert!(!hub.registry.is_reconciled(sibling.machine_id));
    assert!(
        !matches!(
            old_reply,
            Ok(Some(ControlDown {
                msg: Some(control_down::Msg::HelloReply(HelloReply {
                    result: Some(hello_reply::Result::Accepted(_)),
                })),
            }))
        ),
        "replaced stream received a late acceptance"
    );

    drop(current);
    drop(other);
    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn stale_hello_cannot_remove_replacement_drain_capability() -> TestResult {
    stale_hello_publication_case(false).await
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn stale_hello_cannot_grant_replacement_drain_capability() -> TestResult {
    stale_hello_publication_case(true).await
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn stale_drain_writer_cannot_replace_current_challenge() -> TestResult {
    use canterlot_hub::fault_injection::Point;
    use canterlot_proto::limits::CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1;

    let pool = testkit::db().await;
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                dispatch_sweep: Duration::from_secs(3600),
                ..HubTimers::default()
            },
            go_usage_poll: Some(config()),
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let machine = machines::add(&pool, owner, "synthetic-replaced-worker").await?;
    insert_named_lifecycle(&pool, owner, "owner", machine.machine_id).await?;
    let connection = Uuid::now_v7();
    let journal = Uuid::now_v7();
    let caps = [
        "pilot_v1",
        CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
        CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1,
    ];
    let (mut old, _) = connect(&hub, &machine, connection, journal, &caps).await;
    let paused = hub.faults.pause_next(Point::BeforeGoLegacyDrainSync);
    announce_legacy_account(&old, "owner").await;
    let release = timeout(WAIT, paused)
        .await
        .expect("old stream reached drain barrier")?;
    hub.registry.expire_control_for_tests(machine.machine_id);
    let (mut current, _) = connect(&hub, &machine, connection, journal, &caps).await;
    announce_legacy_account(&current, "owner").await;
    let current_id = loop {
        if let control_down::Msg::GoLegacyDrain(request) = current.next().await {
            break Uuid::parse_str(&request.request_id)?;
        }
    };
    release
        .send(())
        .expect("old stream is still inside drain sync");
    while let Ok(Some(message)) = timeout(WAIT, old.stream.message())
        .await
        .expect("stale stream finished after releasing its drain barrier")
    {
        assert!(
            !matches!(message.msg, Some(control_down::Msg::GoLegacyDrain(_))),
            "a replaced stream created a drain request"
        );
    }
    let stored: Uuid = sqlx::query_scalar(
        "select request_id from go_legacy_drain where owner_id=$1 and account='owner' and machine_id=$2",
    ).bind(owner).bind(machine.machine_id).fetch_one(&pool).await?;
    assert_eq!(stored, current_id);
    drop(current);
    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}

#[tokio::test]
async fn named_poll_requires_current_drain_acknowledgment() -> TestResult {
    use canterlot_proto::{
        limits::CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1,
        worker::v1::{GoLegacyDrain, GoLegacySuppressionAck},
    };

    async fn drain(worker: &mut Worker) -> GoLegacyDrain {
        loop {
            if let control_down::Msg::GoLegacyDrain(request) = worker.next().await {
                return request;
            }
        }
    }

    async fn seen(worker: &mut Worker, seq: u64) {
        worker
            .send(control_up::Msg::Heartbeat(Heartbeat {
                seq,
                ..Default::default()
            }))
            .await;
        loop {
            if let control_down::Msg::HeartbeatAck(ack) = worker.next().await
                && ack.seq == seq
            {
                return;
            }
        }
    }

    let pool = testkit::db().await;
    let limits = LimitsConfig::default();
    let mut scheduler_config = config();
    scheduler_config.tick = Duration::from_secs(3600);
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                dispatch_sweep: Duration::from_millis(25),
                ..HubTimers::default()
            },
            limits: limits.clone(),
            go_usage_poll: Some(scheduler_config.clone()),
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let machine = machines::add(&pool, owner, "synthetic-legacy-worker").await?;
    let poller = machines::add(&pool, owner, "synthetic-direct-worker").await?;
    let caps = [
        "pilot_v1",
        CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
        CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1,
    ];
    let connection = Uuid::now_v7();
    let journal = Uuid::now_v7();
    let (mut legacy, accepted) = connect(&hub, &machine, connection, journal, &caps).await;
    assert!(
        accepted
            .iter()
            .any(|cap| cap == CAPABILITY_GO_LEGACY_SUPPRESSION_ACK_V1)
    );
    legacy
        .send(control_up::Msg::MachineReport(MachineReport {
            harnesses: vec![HarnessInfo {
                harness: "opencode".into(),
                provider: "opencode".into(),
                title: "Synthetic OpenCode".into(),
                account: "owner".into(),
                ..Default::default()
            }],
            ..Default::default()
        }))
        .await;
    announce_legacy_account(&legacy, "owner").await;
    assert_eq!(
        next_legacy_status(&mut legacy).await,
        ("owner".into(), false)
    );

    let (mut direct, _) = connect(
        &hub,
        &poller,
        Uuid::now_v7(),
        Uuid::now_v7(),
        &[
            "pilot_v1",
            CAPABILITY_GO_USAGE_POLL_V1,
            CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
        ],
    )
    .await;
    insert_named_lifecycle(&pool, owner, "owner", poller.machine_id).await?;
    let first = drain(&mut legacy).await;
    assert_eq!(first.account, "owner");
    assert_eq!(first.connection_id, connection.to_string());
    drop(legacy);
    wait_connection_gone(&hub.registry, machine.machine_id).await;

    let scheduler = canterlot_hub::go_usage::GoUsageScheduler::new(
        pool.clone(),
        hub.registry.clone(),
        std::sync::Arc::new(limits),
        hub.installation.restore_generation,
        scheduler_config,
    );
    let now = Utc::now();
    designate(&pool, owner, "owner", poller.machine_id, now).await?;
    scheduler.run_once(now).await?;
    assert_eq!(outstanding(&pool, "owner").await, None);

    let (mut legacy, _) = connect(&hub, &machine, connection, journal, &caps).await;
    announce_legacy_account(&legacy, "owner").await;
    let second = drain(&mut legacy).await;
    assert_ne!(
        second.request_id, first.request_id,
        "a reused wire connection ID must get a new challenge"
    );
    let wrong = GoLegacyDrain {
        account: "sibling".into(),
        ..second.clone()
    };
    legacy
        .send(control_up::Msg::GoLegacySuppressionAck(
            GoLegacySuppressionAck {
                worker_fence: String::new(),
                request: Some(wrong),
            },
        ))
        .await;
    legacy
        .send(control_up::Msg::GoLegacySuppressionAck(
            GoLegacySuppressionAck {
                worker_fence: String::new(),
                request: Some(first),
            },
        ))
        .await;
    seen(&mut legacy, 1).await;
    scheduler.run_once(now).await?;
    assert_eq!(outstanding(&pool, "owner").await, None);

    legacy
        .send(control_up::Msg::GoLegacySuppressionAck(
            GoLegacySuppressionAck {
                worker_fence: String::new(),
                request: Some(second.clone()),
            },
        ))
        .await;
    legacy
        .send(control_up::Msg::GoLegacySuppressionAck(
            GoLegacySuppressionAck {
                worker_fence: String::new(),
                request: Some(second),
            },
        ))
        .await;
    seen(&mut legacy, 2).await;
    scheduler.run_once(now).await?;
    let poll = direct.poll().await;
    assert_eq!((poll.account.as_str(), poll.attempt), ("owner", 1));

    let late = machines::add(&pool, owner, "synthetic-late-legacy-worker").await?;
    let (old, hello) =
        open_control(&hub, &late, Uuid::now_v7(), Uuid::now_v7(), &["pilot_v1"]).await;
    assert!(
        matches!(
            hello.result,
            Some(hello_reply::Result::Rejected(rejection))
                if rejection.reason == canterlot_proto::worker::v1::RejectReason::ProtocolIncompatible as i32
        ),
        "named dispatch forbids a new unsuppressible stream before it can poll"
    );
    drop(old);
    drop(legacy);
    drop(direct);
    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}

#[tokio::test]
async fn legacy_suppression_event_notice_wakes_control_sync_without_periodic_tick() -> TestResult {
    let pool = testkit::db().await;
    let hub = testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            timers: HubTimers {
                handshake: Duration::from_secs(5),
                dispatch_sweep: Duration::from_secs(60),
                ..HubTimers::default()
            },
            limits: short_limits(),
            go_usage_poll: Some(config()),
            ..Default::default()
        },
    )
    .await;
    let owner = hub.installation.owner_id;
    let machine = machines::add(&pool, owner, "synthetic-legacy-event").await?;
    let journal = Uuid::now_v7();
    let connection = Uuid::now_v7();
    let (mut worker, caps) = connect(
        &hub,
        &machine,
        connection,
        journal,
        &[
            "pilot_v1",
            CAPABILITY_GO_USAGE_POLL_V1,
            CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
        ],
    )
    .await;
    assert!(
        caps.iter()
            .any(|cap| cap == CAPABILITY_GO_LEGACY_SUPPRESSION_V1)
    );
    let bus = canterlot_hub::bus::EventBus::local();
    let scope = format!("owner:{owner}:conversations");
    let mut notices = bus.subscribe();
    worker
        .send(control_up::Msg::MachineReport(MachineReport {
            worker_version: "1.78.1".into(),
            harnesses: vec![HarnessInfo {
                harness: "opencode".into(),
                provider: "opencode".into(),
                title: "OpenCode".into(),
                account: "account-a".into(),
                models: vec![ModelInfo {
                    id: "opencode-go/deepseek-v4.1-flash".into(),
                    title: "Synthetic model".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }))
        .await;
    // Уведомление отчёта должно дойти до подписки до объявления адреса.
    timeout(WAIT, async {
        loop {
            let notice = notices.recv().await.expect("report notice transport");
            if notice.scope == scope && notice.kind == "limits_providers_changed" {
                break;
            }
        }
    })
    .await
    .expect("current report confirms account-a");
    announce_legacy_account(&worker, "account-a").await;
    assert_eq!(
        next_legacy_status(&mut worker).await,
        ("account-a".to_owned(), false)
    );

    insert_named_lifecycle(&pool, owner, "account-a", machine.machine_id).await?;
    bus.publish(&scope, "limits_pair_invalidated", 0);
    assert_eq!(
        next_legacy_status(&mut worker).await,
        ("account-a".to_owned(), true),
        "post-commit notice must wake sync without waiting for the 60s sweep"
    );
    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}

#[tokio::test]
async fn hub_refuses_suppression_without_usage_poll_gate_even_if_worker_offers_it() -> TestResult {
    let pool = testkit::db().await;
    let hub = testkit::spawn_test_hub_with(pool.clone(), TestHubOptions::default()).await;
    let owner = hub.installation.owner_id;
    let machine = machines::add(&pool, owner, "synthetic-legacy-refusal").await?;
    let journal = Uuid::now_v7();
    let connection = Uuid::now_v7();
    let (mut worker, caps) = connect(
        &hub,
        &machine,
        connection,
        journal,
        &[
            "pilot_v1",
            CAPABILITY_GO_USAGE_POLL_V1,
            CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
        ],
    )
    .await;
    assert!(!caps.iter().any(|cap| cap == CAPABILITY_GO_USAGE_POLL_V1));
    assert!(
        !caps
            .iter()
            .any(|cap| cap == CAPABILITY_GO_LEGACY_SUPPRESSION_V1)
    );
    insert_named_lifecycle(&pool, owner, "account-a", machine.machine_id).await?;
    assert!(
        timeout(Duration::from_millis(200), worker.stream.message())
            .await
            .is_err(),
        "hub without enabled direct poll gate must not send suppression sync"
    );
    drop(worker);
    hub.shutdown.send(()).unwrap();
    hub.join.await??;
    Ok(())
}
