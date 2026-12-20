//! Адрес на выходе настоящего управляющего потока. Источник окон синтетический.
//! Состояние уже подтверждённых пар задаётся в тестовой БД: здесь не проверяется
//! разрешение нового перехода на старом воркере.

#[path = "it/support/task3.rs"]
mod task3;

use std::time::Duration;

use canterlot_hub::{
    config::LimitsConfig,
    crunch,
    go_usage::{self, GoUsageSchedulerConfig},
    grpc::{Ingest as _, PROTOCOL_VERSION},
    ingest::Ingest,
    limits,
    machines::{self, NewMachine},
    session::{Availability, CAPABILITY_GO_LEGACY_SUPPRESSION_V1, CAPABILITY_GO_USAGE_POLL_V1},
    testkit::{self, TestHub, TestHubOptions},
};
use canterlot_proto::{
    go_declarations::{CAPABILITY_GO_DECLARATIONS_V1, SCHEMA_VERSION},
    worker::v1::{control_down::Msg as Down, control_up::Msg as Up, *},
};
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use tokio::{sync::mpsc, time::timeout};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{
    Request, Streaming,
    transport::{Certificate, ClientTlsConfig, Endpoint},
};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(20);
const GO: &str = "opencode";
const MODEL: &str = "opencode-go/deepseek-v4.1-flash";

async fn now(pool: &PgPool) -> DateTime<Utc> {
    sqlx::query_scalar("select clock_timestamp()")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn start(pool: &PgPool) -> TestHub {
    let mut limits = LimitsConfig::default();
    limits.poll_floor.insert(GO.into(), Duration::ZERO);
    testkit::spawn_test_hub_with(
        pool.clone(),
        TestHubOptions {
            limits,
            go_usage_poll: Some(GoUsageSchedulerConfig {
                // Второй запрос будит завершение обработки первого, а не таймер.
                tick: Duration::from_secs(3600),
                startup_invalidate: false,
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
}

async fn named(pool: &PgPool, hub: &TestHub, machine: Uuid, account: &str, origin: &str) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "insert into quota_pair_lifecycle
        (owner_id,provider,account,mode,origin,converted_at,confirmation_id,polling_machine_id)
        values ($1,'opencode',$2,'named',$3,now(),$4,$5)",
    )
    .bind(hub.installation.owner_id)
    .bind(account)
    .bind(origin)
    .bind(Uuid::now_v7())
    .bind(machine)
    .execute(&mut *tx)
    .await
    .unwrap();
    if origin == "converted" {
        sqlx::query(
            "insert into quota_pair_legacy_scopes(owner_id,provider,account,machine_id,harness)
                     values ($1,'opencode',$2,$3,'opencode')",
        )
        .bind(hub.installation.owner_id)
        .bind(account)
        .bind(machine)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    tx.commit().await.unwrap();
}

fn report(legacy: Option<&str>, profiles: &[(&str, &str)]) -> MachineReport {
    let mut report = task3::report();
    report.worker_version = "1.78.1".into();
    report.harnesses.clear();
    for (harness, account) in legacy.map(|a| (GO, a)).into_iter().chain(
        profiles
            .iter()
            .any(|&(_, h)| h == "pi")
            .then_some(("pi", "owner")),
    ) {
        report.harnesses.push(HarnessInfo {
            harness: harness.into(),
            provider: harness.into(),
            title: harness.into(),
            account: account.into(),
            permission_modes: vec!["bypass".into()],
            models: vec![ModelInfo {
                id: MODEL.into(),
                title: MODEL.into(),
                ..Default::default()
            }],
            ..Default::default()
        });
    }
    let mut declarations = GoDeclarations {
        schema_version: SCHEMA_VERSION,
        ..Default::default()
    };
    for &(account, harness) in profiles {
        let source = GoSourceDeclaration {
            account: account.into(),
            profile_id: Uuid::now_v7().to_string(),
            binding_revision: Uuid::now_v7().to_string(),
            source_state: GoSourceState::Ready as i32,
        };
        declarations.launches.push(GoLaunchDeclaration {
            harness: harness.into(),
            account: account.into(),
            profile_id: source.profile_id.clone(),
            binding_revision: source.binding_revision.clone(),
            catalog_state: GoCatalogState::Ready as i32,
            models: vec![MODEL.into()],
            model_details: vec![GoLaunchModel {
                model: MODEL.into(),
                efforts: vec!["medium".into()],
                default_effort: "medium".into(),
            }],
        });
        declarations.sources.push(source);
    }
    assert!(canterlot_proto::go_declarations::valid_declarations(
        &declarations
    ));
    report.go_declarations = Some(declarations);
    report
}

fn request<T>(value: T, machine: &NewMachine) -> Request<T> {
    let mut request = Request::new(value);
    let mut auth = format!("Bearer {}", machine.token)
        .parse::<tonic::metadata::MetadataValue<_>>()
        .unwrap();
    auth.set_sensitive(true);
    request.metadata_mut().insert("authorization", auth);
    request
}

struct Peer {
    machine: Uuid,
    connection: Uuid,
    tx: mpsc::Sender<ControlUp>,
    stream: Streaming<ControlDown>,
    _data: (mpsc::Sender<DataUp>, Streaming<DataDown>),
    snapshots: Vec<LimitsSnapshot>,
    requests: Vec<PollLimits>,
    polls: Vec<GoUsagePoll>,
    statuses: Vec<GoLegacySuppression>,
}

impl Peer {
    async fn connect(hub: &TestHub, machine: &NewMachine, journal: Uuid, legacy: &str) -> Self {
        let connection = Uuid::now_v7();
        let caps = [
            "exec_v1",
            "pilot_v1",
            CAPABILITY_GO_DECLARATIONS_V1,
            CAPABILITY_GO_USAGE_POLL_V1,
            CAPABILITY_GO_LEGACY_SUPPRESSION_V1,
        ];
        let hello = Hello {
            installation_id: hub.installation.installation_id.to_string(),
            restore_generation: hub.installation.restore_generation.to_string(),
            machine_id: machine.machine_id.to_string(),
            connection_id: connection.to_string(),
            cj_journal_id: journal.to_string(),
            boot_id: Uuid::now_v7().to_string(),
            protocol_version: PROTOCOL_VERSION,
            stream_kind: StreamKind::Control as i32,
            optional_capabilities: caps.iter().map(|c| (*c).into()).collect(),
            ..Hello::default()
        };
        let channel = Endpoint::from_shared(format!("https://{}", hub.addr))
            .unwrap()
            .tls_config(
                ClientTlsConfig::new()
                    .ca_certificate(Certificate::from_pem(&hub.pki.ca_pem))
                    .domain_name("localhost"),
            )
            .unwrap()
            .connect()
            .await
            .unwrap();
        let (tx, rx) = mpsc::channel(16);
        tx.send(ControlUp {
            msg: Some(Up::Hello(hello.clone())),
        })
        .await
        .unwrap();
        let mut stream = worker_control_client::WorkerControlClient::new(channel.clone())
            .control(request(ReceiverStream::new(rx), machine))
            .await
            .unwrap()
            .into_inner();
        let Some(Down::HelloReply(HelloReply {
            result: Some(hello_reply::Result::Accepted(accepted)),
        })) = stream.message().await.unwrap().unwrap().msg
        else {
            panic!("control rejected")
        };
        for cap in caps {
            assert!(
                accepted.capabilities.iter().any(|s| s == cap),
                "missing {cap}"
            );
        }
        let (data, rx) = mpsc::channel(8);
        data.send(DataUp {
            msg: Some(data_up::Msg::Hello(Hello {
                stream_kind: StreamKind::Data as i32,
                ..hello
            })),
        })
        .await
        .unwrap();
        let mut down = worker_data_client::WorkerDataClient::new(channel)
            .data(request(ReceiverStream::new(rx), machine))
            .await
            .unwrap()
            .into_inner();
        assert!(matches!(
            down.message().await.unwrap().unwrap().msg,
            Some(data_down::Msg::HelloReply(HelloReply {
                result: Some(hello_reply::Result::Accepted(_))
            }))
        ));
        let mut peer = Self {
            machine: machine.machine_id,
            connection,
            tx,
            stream,
            _data: (data, down),
            snapshots: vec![],
            requests: vec![],
            polls: vec![],
            statuses: vec![],
        };
        peer.send(Up::GoLegacyAccount(GoLegacyAccount {
            account: legacy.into(),
        }))
        .await;
        // До прямого вызова Ingest дождаться разбора объявления тем же потоком.
        peer.send(Up::Heartbeat(Heartbeat {
            seq: 0,
            machine_time_ms: 0,
        }))
        .await;
        peer.until(
            "announcement",
            |m| matches!(m, Down::HeartbeatAck(a) if a.seq == 0),
        )
        .await;
        eprintln!(
            "connected machine={} connection={connection} announced={legacy}",
            peer.machine
        );
        peer
    }

    async fn send(&self, msg: Up) {
        self.tx.send(ControlUp { msg: Some(msg) }).await.unwrap();
    }

    async fn until(&mut self, phase: &str, done: impl Fn(&Down) -> bool) {
        timeout(WAIT, async {
            loop {
                let msg = self
                    .stream
                    .message()
                    .await
                    .unwrap()
                    .expect("control stream ended")
                    .msg
                    .unwrap();
                let reached = done(&msg);
                let id = self.machine;
                match msg {
                    Down::LimitsSnapshot(s) => {
                        let inner: Vec<_> = s
                            .current
                            .iter()
                            .map(|o| (&o.provider, &o.account))
                            .collect();
                        eprintln!(
                            "{phase} {id} LimitsSnapshot {}/{} inner={inner:?}",
                            s.provider, s.account
                        );
                        self.snapshots.push(s);
                    }
                    Down::PollLimits(p) => {
                        eprintln!("{phase} {id} PollLimits {}/{}", p.provider, p.account);
                        self.requests.push(p);
                    }
                    Down::GoUsagePoll(p) => {
                        eprintln!(
                            "{phase} {id} GoUsagePoll {} attempt={} connection={}",
                            p.account, p.attempt, p.connection_id
                        );
                        assert_eq!(p.connection_id, self.connection.to_string());
                        self.polls.push(p);
                    }
                    Down::GoLegacySuppression(s) => {
                        eprintln!(
                            "{phase} {id} GoLegacySuppression {} suppressed={}",
                            s.account, s.suppressed
                        );
                        self.statuses.push(s);
                    }
                    Down::Command(c) => eprintln!("{phase} {id} command={}", c.command_id),
                    Down::HeartbeatAck(a) => eprintln!("{phase} {id} heartbeat={}", a.seq),
                    _ => panic!("unexpected control message in {phase}"),
                }
                if reached {
                    break;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing {phase} frame on {}", self.machine));
    }

    // Heartbeat обслуживается вне очереди снимков. Нужны и он, и маркер на том же
    // FIFO, иначе проверка отсутствия пакета может закончиться до его передачи.
    async fn fence(&mut self, hub: &TestHub, phase: &str, seq: u64) {
        let id = Uuid::now_v7().to_string();
        let command = Command {
            command_id: id.clone(),
            dispatch_attempt: 1,
            execution_id: Uuid::now_v7().to_string(),
            execution_generation: 1,
            kind: Some(command::Kind::CancelInput(CancelInput {
                target_command_id: Uuid::now_v7().to_string(),
                target_dispatch_attempt: 1,
            })),
        };
        hub.registry
            .command_sender(self.machine)
            .expect("command channel")
            .try_send(ControlDown {
                msg: Some(Down::Command(command)),
            })
            .unwrap();
        self.until(
            phase,
            |m| matches!(m, Down::Command(c) if c.command_id == id),
        )
        .await;
        self.send(Up::Heartbeat(Heartbeat {
            seq,
            machine_time_ms: 0,
        }))
        .await;
        self.until(
            phase,
            |m| matches!(m, Down::HeartbeatAck(a) if a.seq == seq),
        )
        .await;
        assert_eq!(
            hub.registry.connection_id(self.machine),
            Some(self.connection)
        );
        assert_eq!(
            hub.registry.availability(self.machine),
            Availability::Available
        );
    }

    async fn apply(&self, pool: &PgPool, hub: &TestHub, report: &MachineReport) {
        // В отличие от heartbeat после отправки отчёта, возврат из Ingest
        // означает, что рассылка именно по этому отчёту закончилась.
        Ingest::new(pool.clone())
            .with_registry(hub.registry.clone())
            .machine_report(self.machine, self.connection, report.clone())
            .await
            .unwrap();
        let pairs = limits::offerings(
            &mut *pool.acquire().await.unwrap(),
            None,
            Some(self.machine),
        )
        .await
        .unwrap();
        eprintln!("report machine={} pairs={pairs:?}", self.machine);
        for s in &report.go_declarations.as_ref().unwrap().sources {
            assert!(
                pairs
                    .iter()
                    .any(|p| p.provider == GO && p.account == s.account)
            );
        }
    }

    fn take_go(&mut self) -> Vec<String> {
        let mut accounts = vec![];
        for s in self.snapshots.drain(..) {
            assert!(
                s.current
                    .iter()
                    .all(|o| o.provider == s.provider && o.account == s.account)
            );
            if s.provider == GO {
                accounts.push(s.account);
            }
        }
        accounts.sort();
        accounts
    }
}

async fn control(pool: &PgPool, hub: &TestHub, peer: &mut Peer) {
    peer.apply(pool, hub, &report(Some("owner"), &[])).await;
    assert!(
        crunch::request_poll(
            pool,
            &hub.registry,
            GO,
            "owner",
            Duration::ZERO,
            now(pool).await
        )
        .await
        .unwrap()
    );
    peer.fence(hub, "legacy-control", 1).await;
    assert_eq!(peer.take_go(), ["owner"]);
    assert_eq!(peer.requests.len(), 1);
    let poll = peer.requests.pop().unwrap();
    assert_eq!(
        (poll.provider.as_str(), poll.account.as_str()),
        (GO, "owner")
    );
    assert!(
        peer.statuses
            .iter()
            .any(|s| s.account == "owner" && !s.suppressed)
    );
}

fn success(p: &GoUsagePoll, at: DateTime<Utc>) -> GoUsagePollResult {
    let window = |percent, hours| {
        let reset = at + chrono::Duration::hours(hours);
        Some(GoUsagePollWindow {
            status: GoUsageWindowStatus::Ok as i32,
            percent: Some(percent),
            resets_at_seconds: reset.timestamp() as u64,
            resets_at_nanos: reset.timestamp_subsec_nanos(),
        })
    };
    GoUsagePollResult {
        account: p.account.clone(),
        profile_id: p.profile_id.clone(),
        binding_revision: p.binding_revision.clone(),
        attempt: p.attempt,
        restore_generation: p.restore_generation.clone(),
        connection_id: p.connection_id.clone(),
        success: Some(GoUsagePollSuccess {
            fetched_at_ms: at.timestamp_millis() as u64,
            rolling: window(21, 4),
            weekly: window(31, 144),
            monthly: window(41, 720),
        }),
        failure: None,
    }
}

async fn publish(
    pool: &PgPool,
    hub: &TestHub,
    peer: &mut Peer,
    report: &MachineReport,
    account: &str,
) {
    if !peer.polls.iter().any(|p| p.account == account) {
        peer.until(
            "initial-demand",
            |m| matches!(m, Down::GoUsagePoll(p) if p.account == account),
        )
        .await;
    }
    let p = peer
        .polls
        .iter()
        .find(|p| p.account == account)
        .unwrap()
        .clone();
    let source = report
        .go_declarations
        .as_ref()
        .unwrap()
        .sources
        .iter()
        .find(|s| s.account == account)
        .unwrap();
    assert_eq!(p.profile_id, source.profile_id);
    assert_eq!(p.binding_revision, source.binding_revision);
    assert_eq!(
        p.restore_generation,
        hub.installation.restore_generation.to_string()
    );
    // COMMIT ещё не означает, что push_limits_snapshot закончил работу. Оставляем
    // потребность на той же паре; после обработки ответа её подхватит планировщик.
    let mut tx = pool.begin().await.unwrap();
    let demand =
        go_usage::request_poll_in_tx(&mut tx, hub.installation.owner_id, account, now(pool).await)
            .await
            .unwrap();
    assert_eq!(demand.active_attempt, Some(p.attempt));
    tx.commit().await.unwrap();
    peer.send(Up::GoUsagePollResult(success(&p, now(pool).await)))
        .await;
    peer.until("publication", |m| matches!(m, Down::GoUsagePoll(next) if next.account == account && next.attempt > p.attempt)).await;
    let rows: Vec<(Uuid, Uuid, i64, i32)> = sqlx::query_as(
        "select source_machine_id, connection_id, attempt, weekly_percent
        from go_usage_snapshots where account=$1",
    )
    .bind(account)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [(peer.machine, peer.connection, p.attempt as i64, 31)]
    );
}

#[tokio::test]
async fn publication_never_pushes_a_direct_quota_to_the_legacy_cache() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = start(&pool).await;
    let owner = hub.installation.owner_id;
    let a = machines::add(&pool, owner, "mixed").await.unwrap();
    let b = machines::add(&pool, owner, "unrelated").await.unwrap();
    let c = machines::add(&pool, owner, "pi-only").await.unwrap();
    let mut mixed = Peer::connect(&hub, &a, Uuid::now_v7(), "owner").await;
    control(&pool, &hub, &mut mixed).await;
    let mut other = Peer::connect(&hub, &b, Uuid::now_v7(), "delta").await;
    let mut pi = Peer::connect(&hub, &c, Uuid::now_v7(), "owner").await;
    named(&pool, &hub, a.machine_id, "beta", "fresh").await;
    named(&pool, &hub, a.machine_id, "gamma", "fresh").await;
    named(&pool, &hub, c.machine_id, "theta", "fresh").await;
    let profiles = report(Some("owner"), &[("beta", "pi"), ("gamma", GO)]);
    let pi_only = report(None, &[("theta", "pi")]);
    mixed.apply(&pool, &hub, &profiles).await;
    pi.apply(&pool, &hub, &pi_only).await;
    other.apply(&pool, &hub, &report(Some("delta"), &[])).await;
    for peer in [&mut mixed, &mut other, &mut pi] {
        peer.fence(&hub, "setup-report", 2).await;
        peer.take_go();
    }
    // После маркера больше нет отчётов машины. Ответ возвращается только на
    // полученную попытку и только от назначенного источника.
    publish(&pool, &hub, &mut mixed, &profiles, "beta").await;
    publish(&pool, &hub, &mut pi, &pi_only, "theta").await;
    for peer in [&mut mixed, &mut other, &mut pi] {
        peer.fence(&hub, "after-publication", 3).await;
        assert!(peer.requests.is_empty());
    }
    assert!(other.polls.is_empty());
    assert!(
        mixed
            .polls
            .iter()
            .all(|p| matches!(p.account.as_str(), "beta" | "gamma"))
    );
    assert!(pi.polls.iter().all(|p| p.account == "theta"));
    let frames = [mixed.take_go(), other.take_go(), pi.take_go()];
    drop((mixed, other, pi));
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
    assert_eq!(
        frames,
        [Vec::<String>::new(), vec![], vec![]],
        "direct publication leaked to mixed / unrelated / Pi-only"
    );
}

#[tokio::test]
async fn repeated_report_and_reconnect_send_only_confirmed_legacy_addresses() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = start(&pool).await;
    let owner = hub.installation.owner_id;
    let a = machines::add(&pool, owner, "mixed").await.unwrap();
    let journal = Uuid::now_v7();
    let mut peer = Peer::connect(&hub, &a, journal, "owner").await;
    control(&pool, &hub, &mut peer).await;
    named(&pool, &hub, a.machine_id, "beta", "fresh").await;
    named(&pool, &hub, a.machine_id, "gamma", "fresh").await;
    let profiles = report(Some("owner"), &[("beta", "pi"), ("gamma", GO)]);
    let mut frames = vec![];
    for (name, legacy, account, origin) in [
        ("pi-only", None, "theta", "fresh"),
        ("overlap", Some("alpha"), "alpha", "converted"),
    ] {
        let m = machines::add(&pool, owner, name).await.unwrap();
        named(&pool, &hub, m.machine_id, account, origin).await;
        let mut recipient =
            Peer::connect(&hub, &m, Uuid::now_v7(), legacy.unwrap_or("owner")).await;
        recipient
            .apply(
                &pool,
                &hub,
                &report(
                    legacy,
                    &[(account, if legacy.is_some() { GO } else { "pi" })],
                ),
            )
            .await;
        recipient.fence(&hub, name, 1).await;
        assert!(recipient.requests.is_empty());
        frames.push(recipient.take_go());
    }
    for seq in 2..=4 {
        peer.apply(&pool, &hub, &profiles).await;
        peer.fence(&hub, "report-only", seq).await;
        assert!(peer.requests.is_empty());
        frames.push(peer.take_go());
        if seq == 3 {
            let old = peer.connection;
            drop(peer);
            timeout(WAIT, async {
                while hub.registry.connection_id(a.machine_id).is_some() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            peer = Peer::connect(&hub, &a, journal, "owner").await;
            assert_ne!(peer.connection, old);
        }
    }
    // Ни на один прямой запрос не отвечали: даже пустой снимок пришёл от отчёта.
    assert_eq!(
        sqlx::query_scalar::<_, i64>("select count(*) from go_usage_snapshots")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    drop(peer);
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
    assert_eq!(
        frames,
        [vec![], vec![], vec!["owner"], vec!["owner"], vec!["owner"]],
        "report destinations: Pi-only / converted / mixed / repeat / reconnect"
    );
}

#[tokio::test]
async fn mixed_legacy_report_keeps_the_valid_window_not_the_late_or_foreign_one() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = start(&pool).await;
    let m = machines::add(&pool, hub.installation.owner_id, "mixed")
        .await
        .unwrap();
    let mut peer = Peer::connect(&hub, &m, Uuid::now_v7(), "owner").await;
    control(&pool, &hub, &mut peer).await;
    let mut catalog = report(Some("owner"), &[]);
    catalog.harnesses.extend(task3::report().harnesses);
    peer.apply(&pool, &hub, &catalog).await;
    peer.fence(&hub, "before-conversion", 2).await;
    assert_eq!(peer.take_go(), ["owner"]);
    let at = now(&pool).await;
    hub.registry
        .observe_clock(m.machine_id, at.timestamp_millis() as u64, at);
    let reading = |provider: &str, account: &str, used_permille| LimitObservation {
        provider: provider.into(),
        account: account.into(),
        window: LimitWindow::Weekly as i32,
        used_permille,
        observed_machine_ms: at.timestamp_millis() as u64,
        resets_at_ms: (at + chrono::Duration::days(4)).timestamp_millis() as u64,
        data_confidence: LimitDataConfidence::Exact as i32,
    };
    named(&pool, &hub, m.machine_id, "owner", "converted").await;
    Ingest::new(pool.clone())
        .with_registry(hub.registry.clone())
        .limits_report(
            m.machine_id,
            LimitsReport {
                observations: vec![
                    reading(GO, "owner", 950),
                    reading(GO, "foreign", 870),
                    reading("claude", "owner", 230),
                ],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    peer.fence(&hub, "mixed-late", 3).await;
    assert!(peer.snapshots.iter().any(|s| {
        s.provider == "claude"
            && s.account == "owner"
            && s.current
                .iter()
                .any(|o| o.account == "owner" && o.provider == "claude" && o.used_permille == 230)
    }));
    assert!(peer.take_go().is_empty());
    let history: Vec<(String,String)> = sqlx::query_as("select provider,account from limit_snapshots where machine_id=$1 order by provider,account")
        .bind(m.machine_id).fetch_all(&pool).await.unwrap();
    drop(peer);
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
    assert_eq!(history, [("claude".to_owned(), "owner".to_owned())]);
}

#[tokio::test]
async fn replaceable_snapshot_pressure_does_not_revoke_a_healthy_stream() {
    let pool = canterlot_hub::testkit::db().await;
    let hub = start(&pool).await;
    let m = machines::add(&pool, hub.installation.owner_id, "pressure")
        .await
        .unwrap();
    let mut peer = Peer::connect(&hub, &m, Uuid::now_v7(), "owner").await;
    control(&pool, &hub, &mut peer).await;
    let sender = hub.registry.command_sender(m.machine_id).unwrap();
    // Бронируем все слоты без закрытия канала и без гонки с читающим потоком.
    let mut permits = vec![];
    while let Ok(permit) = sender.try_reserve() {
        permits.push(permit);
    }
    assert!(!permits.is_empty() && !sender.is_closed());
    limits::push_limits_snapshot(&pool, &hub.registry, GO, "owner")
        .await
        .unwrap();
    drop(permits);
    assert_eq!(
        hub.registry.connection_id(m.machine_id),
        Some(peer.connection),
        "hub revoked healthy recipient on Full"
    );
    peer.fence(&hub, "after-pressure", 2).await;
    drop(peer);
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}

#[cfg(feature = "fault-injection")]
async fn queued_before_conversion(poll: bool) {
    let pool = canterlot_hub::testkit::db().await;
    let hub = start(&pool).await;
    let m = machines::add(&pool, hub.installation.owner_id, "queued")
        .await
        .unwrap();
    let mut peer = Peer::connect(&hub, &m, Uuid::now_v7(), "owner").await;
    control(&pool, &hub, &mut peer).await;
    let pause = hub
        .faults
        .pause_next(canterlot_hub::fault_injection::Point::BeforeCommandSend);
    if poll {
        assert!(
            crunch::request_poll(
                &pool,
                &hub.registry,
                GO,
                "owner",
                Duration::ZERO,
                now(&pool).await
            )
            .await
            .unwrap()
        );
    } else {
        limits::push_limits_snapshot(&pool, &hub.registry, GO, "owner")
            .await
            .unwrap();
    }
    let release = timeout(WAIT, pause).await.unwrap().unwrap();
    named(&pool, &hub, m.machine_id, "owner", "converted").await;
    release.send(()).unwrap();
    peer.fence(&hub, "after-conversion", 2).await;
    assert!(
        peer.take_go().is_empty(),
        "queued snapshot survived conversion"
    );
    assert!(peer.requests.is_empty(), "queued poll survived conversion");
    drop(peer);
    hub.shutdown.send(()).unwrap();
    hub.join.await.unwrap().unwrap();
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn recheck_snapshot_at_send() {
    queued_before_conversion(false).await;
}

#[cfg(feature = "fault-injection")]
#[tokio::test]
async fn recheck_poll_at_send() {
    queued_before_conversion(true).await;
}
